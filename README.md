# kivy-time

A temporal key/value database: each key maps to a time (plus an optional typed value), with a reverse `time → keys` index, repeats (simple and cron), and due-time events delivered over a socket, HTTP (SSE/WebSocket), the Redis protocol, webhooks and hooks. Written in Rust.

Status: pre-release. See [plan.md](plan.md) for the roadmap.

[Documentation site](https://shutdown57.github.io/kivy-time/) · [Documentation on GitHub](docs/README.md)

## Quickstart

```sh
cargo install --locked --path crates/kivy-time-cli    # or a release binary, package or image
kivy-time serve &                                      # data in ~/.local/share/kivy-time, socket in $XDG_RUNTIME_DIR/kivy-time

kivy-time set invoices/42 +10s --value-json '{"amount": 120}'
kivy-time get invoices/42
kivy-time watch 'invoices/*'          # prints the event when it fires
kivy-time set backup/nightly +1m --schedule '0 3 * * *'   # 03:00 every day
kivy-time next -n 5
```

The HTTP API is on `127.0.0.1:7170`:

```sh
curl -X PUT localhost:7170/v1/keys/invoices%2F43 -H 'content-type: application/json' -d '{"time": "+1m", "value": 7}'
curl -N 'localhost:7170/v1/watch?filter=invoices/*'
```

See [getting started](docs/getting-started.md) and [examples](examples/) in Rust, Python, Node, and shell. Reference pages cover the [CLI](docs/cli.md), [config](docs/config.md), [HTTP](docs/http.md), [RESP](docs/resp.md), [socket protocol](docs/protocol.md), [time formats](docs/formats.md), [schedules](docs/cron.md), [events](docs/events.md), [webhooks](docs/webhooks.md), [durability](docs/durability.md), [operations](docs/operations.md) (systemd, Docker, metrics), and [security](docs/security.md).

## Known limits

- One process on one Linux machine: no replication or clustering. Copy data with `kivy-time admin backup` / `restore`.
- Times are POSIX nanoseconds, 1677-09-21 to 2262-04-11; leap seconds are not counted ([formats](docs/formats.md)).
- A transaction, and so a compare-and-set, must keep all its keys in one shard; use hash tags ([sharding](docs/sharding.md)).
- Keys up to 1 KiB and values up to 1 MiB by default (`[limits]`).
- Plain watch is best effort; durable subscriptions, webhooks and hooks are at least once ([events](docs/events.md)).
- `durability = "sync"` is the same as `group` for now. Power-loss tests are not done yet; crash tests are ([durability](docs/durability.md#tests)).
- `memory_budget_bytes` measures the whole process's anonymous resident memory (`RssAnon`), allocator caches included.
- `scheduler.realtime_priority` is not applied yet.
- `kivy-time admin reshard` works on the memory engine only.
- Durations have no months or years (use a `calendar` schedule); CSV import has no quoting.

## Install

- **systemd:** `packaging/systemd/kivy-time.service` (system, hardened) or `kivy-time-user.service` (`systemctl --user`).
- **Docker:** `docker run -v kivy-time-data:/data ghcr.io/shutdown57/kivy-time`; `packaging/compose/` adds Prometheus and Grafana.
- **Arch:** `packaging/arch/PKGBUILD`. **Debian/Fedora:** `packaging/nfpm.yaml` builds .deb and .rpm.

## Build

```sh
cargo build --workspace
just ci   # fmt, clippy, tests, cargo-deny
```

See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
