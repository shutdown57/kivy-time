# loop

A temporal key/value database: each key maps to a time (plus an optional typed value), with a reverse `time → keys` index, repeats (simple and cron), and due-time events delivered over a socket, HTTP (SSE/WebSocket), the Redis protocol, webhooks and hooks. Written in Rust.

Status: pre-release. See [plan.md](plan.md) for the roadmap.

## Quickstart

```sh
cargo install --locked --path crates/loop-cli    # or a release binary, package or image
loop serve &                                      # data in ~/.local/share/loop, socket in $XDG_RUNTIME_DIR/loop

loop set invoices/42 +10s --value '{"amount": 120}'
loop get invoices/42
loop watch 'invoices/*'          # prints the event when it fires
loop set backup/nightly +1m --schedule '0 3 * * *'   # repeats
loop next -n 5
```

The HTTP API is on `127.0.0.1:7170`:

```sh
curl -X PUT localhost:7170/v1/keys/invoices%2F43 -H 'content-type: application/json' -d '{"time": "+1m", "value": 7}'
curl -N 'localhost:7170/v1/watch?filter=invoices/*'
```

More: [examples/](examples/) (Rust, Python, Node, shell), [docs/](docs/): [config](docs/config.md), [CLI](docs/cli.md), [HTTP](docs/http.md), [RESP](docs/resp.md), [webhooks](docs/webhooks.md), [durability](docs/durability.md), [operations](docs/operations.md) (systemd, Docker, metrics), [tuning](docs/tuning.md), [versioning](docs/versioning.md).

## Install

- **systemd:** `packaging/systemd/loop.service` (system, hardened) or `loop-user.service` (`systemctl --user`).
- **Docker:** `docker run -v loop-data:/data ghcr.io/shutdown57/kv-time`; `packaging/compose/` adds Prometheus and Grafana.
- **Arch:** `packaging/arch/PKGBUILD`. **Debian/Fedora:** `packaging/nfpm.yaml` builds .deb and .rpm.

## Build

```sh
cargo build --workspace
just ci   # fmt, clippy, tests, cargo-deny
```

See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT), at your option.
