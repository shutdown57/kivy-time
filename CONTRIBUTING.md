# Contributing

- `just ci` runs what CI runs: fmt, clippy (pedantic, `-D warnings`), tests, `cargo deny`.
- `examples/run.sh` runs every example against a fresh server.
- No `unsafe` (the workspace lints deny it). New dependencies must pass `deny.toml`.
- Commits follow [Conventional Commits](https://www.conventionalcommits.org/) (`feat:`, `fix:`, `docs:`, ...). release-plz builds the changelog and the version bump from them.
- A change to the socket protocol, the on-disk format or the HTTP API also updates its doc and, when it breaks compatibility, its version ([docs/versioning.md](docs/versioning.md)).
- New metrics go in `METRICS` (`crates/loop-server/src/metrics.rs`) and `docs/operations.md`; a test checks both.

Contributions are dual-licensed MIT OR Apache-2.0, like the project.
