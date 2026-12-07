# Changelog

All notable changes are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); release-plz
writes the entries from Conventional Commits. Protocol, on-disk format and
HTTP API versions are stated per release ([docs/versioning.md](docs/versioning.md)).

## [Unreleased]

## [0.0.0](https://github.com/shutdown57/kivy-time/releases/tag/v0.0.0) - 2026-12-07

### Added

- value-only writes with generated time keys, optional write time
- Docker, packages, release tooling and docs (P15)
- export/import, format fixtures and per-shard stats (P13b)
- *(core)* consistent backups and restore (P13a)
- *(core)* io_uring WAL I/O with runtime fallback (P12c)
- *(core)* generic write path and fjall engine (P12a)
- *(server)* HTTP API core (P9a)
- *(cli)* tokens, completions, man, profiles, online admin (P8b)
- binary protocol, Unix socket server, client and CLI (P8a)
- *(core)* schedules and cron with the DST rule (P6)
- *(core)* shards, writer threads, merged reads, reshard (P5)
- *(core)* WAL, flusher, snapshots and crash recovery (P4)
- *(server,cli)* config, logging, metrics; loop config/time commands (P1)

### Other

- soak, SIGKILL and ENOSPC chaos, latency benchmarks (P16b)
- scaffold workspace and CI (P0)

First release in preparation: protocol 1, on-disk format 1, HTTP API v1.
