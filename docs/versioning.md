# Versions

Four versions move independently. Each changes only when its own contract
changes.

| What | Current | Where | Compatibility |
|---|---|---|---|
| Crates (`kivy-time-core`, `kivy-time-client`, ...) | `version` in `Cargo.toml` (one for the workspace) | `Cargo.toml`, the `v<version>` git tag and the image tags | SemVer. `cargo-semver-checks` guards `kivy-time-core` and `kivy-time-client` in release PRs. |
| Socket protocol | 1 | `Hello`/`Welcome` ([protocol.md](protocol.md)) | Clients send a version range; the server picks one. New messages and fields come with feature bits, not a version bump. |
| On-disk format | 1 | `MANIFEST` `format_version`, `BACKUP.json` | A build reads every older format and refuses newer ones. `tests/fixtures/v1` is a data dir every build must open. |
| HTTP API | v1 | the `/v1/` path prefix, `openapi.json` | Additions only within v1. A breaking change becomes `/v2/`, with `/v1/` kept alongside. |

`kivy-time --version` and `Welcome.server_version` give the crate version; the
others are fixed per release and listed in its changelog entry.
