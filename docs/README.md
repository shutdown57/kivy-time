# kivy-time documentation

The pages are grouped by what you need. Tutorials teach, how-to guides
solve one task, reference pages describe everything exactly, and
explanations give the background ([Diátaxis](https://diataxis.fr/)).

## Tutorials

| Page | |
|---|---|
| [getting-started.md](getting-started.md) | Start a server, schedule keys, watch them fire, consume a subscription, use HTTP and RESP |

## How-to guides

| Page | |
|---|---|
| [install.md](install.md) | Release binaries, source, Arch, .deb/.rpm, systemd, Docker |
| [operations.md](operations.md) | Running in production: metrics, alerts, logging, backups, capacity, systemd, Docker |
| [upgrade.md](upgrade.md) | Upgrading, backup and restore, changing engine or shard count, moving machines |
| [troubleshooting.md](troubleshooting.md) | Symptoms, causes and fixes |
| [tuning.md](tuning.md) | Fire lateness, throughput, memory, filesystems |
| [sdk.md](sdk.md) | The Rust client, and clients in other languages |

## Reference

| Page | |
|---|---|
| [cli.md](cli.md) | Every `kivy-time` command and flag, exit codes |
| [config.md](config.md) | Every setting in `kivy-time.toml` |
| [http.md](http.md) | The HTTP API: auth, routes, SSE, WebSocket |
| [openapi.json](openapi.json) | OpenAPI 3.1 description of the HTTP API |
| [resp.md](resp.md) | The Redis protocol frontend and `KT.*` commands |
| [protocol.md](protocol.md) | The Unix-socket wire protocol |
| [events.md](events.md) | Watches, durable subscriptions, the DLQ, catch-up |
| [webhooks.md](webhooks.md) | Webhook endpoints and hook commands |
| [errors.md](errors.md) | Error codes and how each frontend shows them |
| [formats.md](formats.md) | Time, duration and value formats |
| [cron.md](cron.md) | Cron expressions and DST rules |
| [security.md](security.md) | Tokens, scopes, socket access, threat model |
| [versioning.md](versioning.md) | What each version number promises |
| [glossary.md](glossary.md) | Terms |

## Explanation

| Page | |
|---|---|
| [concepts.md](concepts.md) | The data model: keys, entries, modes, repeats, events |
| [architecture.md](architecture.md) | Crates, shards, the write and fire paths, frontends |
| [durability.md](durability.md) | WAL, fsync, snapshots, recovery, durability modes |
| [sharding.md](sharding.md) | Routing, hash tags, transactions across shards |
| [benchmarks.md](benchmarks.md) | Measured throughput and latency, and what limits them |

## Contributing

| Page | |
|---|---|
| [CONTRIBUTING.md](../CONTRIBUTING.md) | Rules for changes |
| [testing.md](testing.md) | Test kinds, slow and chaos tests, fuzzing, CI |
| [architecture.md](architecture.md) | Where the code for each part lives |
| [examples/](../examples/README.md) | Working clients in Rust, Python, Node and shell |
