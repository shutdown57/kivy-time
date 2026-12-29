# Changelog

All notable changes are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); release-plz
writes the entries from Conventional Commits. Protocol, on-disk format and
HTTP API versions are stated per release ([docs/versioning.md](docs/versioning.md)).

## [Unreleased]

## [0.1.2](https://github.com/shutdown57/kivy-time/compare/v0.1.1...v0.1.2) - 2026-12-29

### Fixed

- *(core)* clippy on the io-uring build without failpoints
- *(core)* cron occurrences are whole seconds
- keep WAL segments' preallocated zeros out of memory on recovery ([#5](https://github.com/shutdown57/kivy-time/pull/5))
- *(ci)* rustfmt, example timeouts, scheduler test lead time
- *(server)* raise the recursion limit before rustc rejects it
- *(ci)* green main
- *(http)* don't log a long poll's wait as a slow request
- rename follow-ups and doc corrections

### Other

- fix four flaky tests at their cause ([#7](https://github.com/shutdown57/kivy-time/pull/7))
- *(deps)* Rust 1.95, quick_cache 1.0, mimalloc 3.7, tokio-tungstenite 0.30
- [**breaking**] rename the project from loop to kivy-time
- *(release)* version-safe releases

## [0.1.1](https://github.com/shutdown57/kivy-time/compare/v0.1.0...v0.1.1) - 2026-12-09

### Fixed

- Writes are no longer refused with `OVERLOADED` for seconds after every start when `limits.memory_budget_bytes` is set. WAL recovery used to hold every segment in memory, preallocated zeros included, on all shards at once (about 2 GiB for 16 shards), which could also get the process OOM-killed at startup under a cgroup limit. It now keeps only the written part of each segment ([#5](https://github.com/shutdown57/kivy-time/pull/5)).
- `limits.memory_budget_bytes` counts anonymous memory (`RssAnon`) instead of `VmRSS` ([#5](https://github.com/shutdown57/kivy-time/pull/5)).

### Added

- Metrics `kivy_time_memory_anon_bytes` and `kivy_time_memory_over_budget`, and a `KivyTimeOverMemoryBudget` alert example in docs/operations.md ([#5](https://github.com/shutdown57/kivy-time/pull/5)).

## [0.1.0] - 2026-12-08

First release: protocol 1, on-disk format 1, HTTP API v1.

### Changed (BREAKING): the project is renamed from loop to kivy-time

| What | Before | Now |
|---|---|---|
| Binary | `loop` | `kivy-time` |
| Crates | `loop-core`, `loop-proto`, `loop-server`, `loop-client`, `loop-cli` | `kivy-time-*` |
| Environment (config overrides, CLI, hook commands) | `LOOP_*` | `KIVY_TIME_*` |
| Config | `~/.config/loop/loop.toml`, `/etc/loop/loop.toml`, `~/.config/loop/cli.toml` | `~/.config/kivy-time/kivy-time.toml`, `/etc/kivy-time/kivy-time.toml`, `~/.config/kivy-time/cli.toml` |
| Default data, socket, log | `~/.local/share/loop`, `loop.sock`, `loop.log` | `~/.local/share/kivy-time`, `kivy-time.sock`, `kivy-time.log` |
| RESP | `LOOP.*`, `loop:due:<key>`, `loop:due` / `loop:time` | `KT.*`, `kt:due:<key>`, `kt:due` / `kt:time` |
| Webhook event type | `loop.due` | `kivy-time.due` |
| Metrics, log targets | `loop_*`, `loop::access`, `loop::slow` | `kivy_time_*`, `kivy_time::access`, `kivy_time::slow` |
| New tokens | `loop_…` | `kt_…` |
| systemd units, packages, image | `loop.service`, `loop`, `ghcr.io/shutdown57/kv-time` | `kivy-time.service`, `kivy-time` (replaces and conflicts with `loop`), `ghcr.io/shutdown57/kivy-time` |

The data format and tokens are unchanged: old WAL segments and snapshots (magic `LOOP`) are read, and `loop_…` tokens are accepted. But every default location moved, so an upgraded server starts empty until its data is moved. Step by step, in [docs/upgrade.md](docs/upgrade.md#moving-from-loop-to-kivy-time):
- stop the old server (`systemctl disable --now loop`);
- move the data: `~/.local/share/loop`, `/var/lib/private/loop` (system unit), `~/.local/state/loop` (user unit) or the `loop-data` volume; or set `server.data_dir`;
- move the config files to the new paths, or pass `-c`;
- rename `LOOP_*` variables (the CLI warns about any still set);
- switch Redis clients to `KT.*` and webhook receivers to `kivy-time.due`;
- switch dashboards and alerts to `kivy_time_*`.
