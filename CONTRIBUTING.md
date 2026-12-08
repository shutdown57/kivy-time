# Contributing

- Start with [docs/architecture.md](docs/architecture.md) (how the code fits together) and [docs/testing.md](docs/testing.md) (every kind of test and how to run it).
- `just ci` runs what CI runs: fmt, clippy (pedantic, `-D warnings`), tests, `cargo deny`, `typos`, `cargo shear`.
- `examples/run.sh` runs every example against a fresh server.
- No `unsafe` (the workspace lints deny it). New dependencies must pass `deny.toml`.
- Commits follow [Conventional Commits](https://www.conventionalcommits.org/) (`feat:`, `fix:`, `docs:`, ...). release-plz builds the changelog and the version bump from them.
- Docs live in `docs/` ([index](docs/README.md)). `crates/kivy-time-cli/tests/docs.rs` fails when a CLI command or flag, RESP command, HTTP route or error code is missing from its reference page, or a relative link is broken. A new page must also be listed in `docs/README.md`: the documentation site takes its groups and order from there ([docs/testing.md](docs/testing.md#documentation-site)).
- A change to the socket protocol, the on-disk format or the HTTP API also updates its doc and, when it breaks compatibility, its version ([docs/versioning.md](docs/versioning.md)).
- New metrics go in `METRICS` (`crates/kivy-time-server/src/metrics.rs`) and `docs/operations.md`; a test checks both.

Contributions are dual-licensed MIT OR Apache-2.0, like the project.
