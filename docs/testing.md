# Testing

How kivy-time is tested, and how to run each kind of test. Architecture for
contributors is in [architecture.md](architecture.md).

## Everyday

```sh
just ci          # lint + test + deny + hygiene: what CI runs on every push
just test        # tests only
```

| Recipe | Runs |
|---|---|
| `just lint` | `cargo fmt --check`; `cargo clippy` (pedantic, `-D warnings`) on the workspace and on `kivy-time-core` with `failpoints`; rustdoc with `-D warnings` on `kivy-time-client` and `kivy-time-proto` |
| `just test` | `cargo nextest run --workspace`, doc tests, the failpoint suites (`store_failpoints`, `wal_warnings`) |
| `just deny` | `cargo deny check` (licenses, advisories, sources; `deny.toml`) |
| `just hygiene` | `typos`, `cargo shear` (unused dependencies) |
| `just fuzz 60` | every fuzz target for 60 s each (nightly, `cargo-fuzz`) |

Needs `cargo-nextest`, `cargo-deny`, `typos-cli` and `cargo-shear`.

## Kinds of tests

| Kind | Where | What it proves |
|---|---|---|
| Unit | `#[cfg(test)]` in each crate | parsers, codecs, small rules |
| Engine | `kivy-time-core/tests/engine.rs`, `db.rs`, `repeat.rs`, `subs.rs`, `vlog.rs` | the semantics of each op, repeats, subscriptions, the value log |
| Model | `engine_model.rs` (proptest) | random op sequences agree with a `BTreeMap` model |
| Property | `cron.rs`, `time.rs` (proptest) | schedules and time parsing over random input. Failing cases are kept in `*.proptest-regressions` and replayed. |
| Concurrency | `engine_concurrency.rs` | readers never block the writer and always see a consistent snapshot |
| Linearizability | `kivy-time-client/tests/lin.rs` | get / set / cas from concurrent clients on a real server, checked by stateright |
| Storage | `store.rs`, `backup.rs`, `reshard.rs`, `uring.rs` | WAL, snapshots, recovery, backups, reshard, the io_uring path |
| Fault injection | `store_failpoints.rs`, `wal_warnings.rs` (feature `failpoints`) | failed writes and fsyncs, rollbacks, stall and slow-fsync warnings |
| Crash | `crash.rs` | SIGKILL at a random moment: every acknowledged write survives, and recovery finds an exact prefix of the workload |
| Format | `format.rs`, `tests/fixtures/v1/` | every build opens data directories of earlier formats and refuses newer ones |
| Scheduler | `scheduler.rs` | timing, clock jumps, startup catch-up, bursts, lateness |
| Server | `kivy-time-server/tests/` | config layering, HTTP routes (and that `openapi.json` matches), RESP, webhooks, logging |
| CLI | `kivy-time-cli/tests/cli.rs`, `e2e/cli.rs` (test name `e2e_cli`) | every command against a real `kivy-time serve` |
| Docs | `kivy-time-cli/tests/docs.rs` | every CLI command and flag, RESP command, HTTP route and error code is in its reference page; every page is in [README.md](README.md); every relative link resolves |

### Switches

| Variable | Effect |
|---|---|
| `KIVY_TIME_TEST_ENGINE=fjall` | runs `db`, `subs`, `scheduler`, `backup` and the e2e suite on the fjall engine |
| `KIVY_TIME_CRASH_RUNS=200` | crash test iterations (default 40 per mode) |
| `STANDARDWEBHOOKS_PYTHON=PATH` | Python with the `standardwebhooks` package, to check signatures against the official library |
| `UPDATE_OPENAPI=1` | `cargo test -p kivy-time-server --test http openapi` rewrites `docs/openapi.json` instead of failing on a difference |

## Slow and external tests

| Command | What |
|---|---|
| `cargo test --release -p kivy-time-cli --test soak -- --ignored --nocapture` | Soak: mixed load while RSS, fds and latency are sampled, and a SIGKILL loop. `KIVY_TIME_SOAK_SECS` sets the length (default 60). |
| `cargo test --release -p kivy-time-cli --test latency -- --ignored --nocapture` | Round-trip latency over the socket and HTTP |
| `cargo test --release -p kivy-time-core --test scheduler -- --ignored --nocapture` | Fire lateness |
| `cargo test --release -p kivy-time-core --test fjall bench -- --ignored --nocapture` | fjall engine benchmark |
| `cargo bench -p kivy-time-core` (`engine`, `engine_par`, `memory`, `shards`), `-p kivy-time-client` (`pipeline`), `-p kivy-time-server` (`json`) | Criterion benchmarks; results in [benchmarks.md](benchmarks.md) |
| `tests/chaos/enospc.sh` | A real full disk: a 48 MiB tmpfs in a user and mount namespace (no root) |
| `tests/chaos/lazyfs.sh` | Power loss with LazyFS, in Docker (needs `/dev/fuse` and `SYS_ADMIN` in the container) |
| `tests/clients/run.sh` | redis-py, ioredis, go-redis, Jedis and redis-rs against the RESP frontend, each in its official Docker image |
| `examples/run.sh` | every example against a fresh server |

The scripts under `tests/` take the binary as their first argument (default
`target/release/kivy-time`), so build it first: `cargo build --release -p kivy-time-cli`.
`examples/run.sh` builds `target/debug/kivy-time` itself; its argument is a
name filter (`examples/run.sh python`).
None of them uses a virtual machine.

## Fuzzing

Targets in `fuzz/fuzz_targets/`: `frame`, `handshake`, `resp`, `wal`,
`snapshot`, `cron`, `time_parse`, `http_json`.

```sh
cd fuzz && cargo +nightly fuzz run resp -- -max_total_time=60
```

The `fuzz` workflow runs each target for 10 minutes every night.

## CI

`.github/workflows/ci.yml`, on every push and pull request:

- **Lint.** fmt, clippy (also with `io-uring,failpoints`), and rustdoc with
  `-D warnings` for `kivy-time-client` and `kivy-time-proto`.
- **Tests.** The test suite on x86_64 and arm64, plus:
  - the io_uring path
  - the fjall engine run
  - the musl target with mimalloc
- **Other jobs:**
  - the Redis client matrix, the LazyFS power-loss test and the examples
  - coverage (`cargo llvm-cov`)
  - `typos`, `cargo shear`
  - `cargo-semver-checks` of `kivy-time-core` and `kivy-time-client` against the last `v*` tag

`.github/workflows/site.yml` builds and checks the documentation site
([Documentation site](#documentation-site)).

## Documentation site

`site/` builds these pages into a static site with Nuxt
([Docus](https://docus.dev)). `docs/` stays the only source: the site reads it
at build time and changes nothing in it. It needs Node (version in
`site/.nvmrc`).

```sh
just site       # build into site/.output/public, then check it
just site-dev   # http://localhost:3000, reloads when docs/ changes
```

- **Where a page goes.** Its group and order come from the tables in
  [README.md](README.md), so a page missing from there fails the build. Its
  title is its `# ` heading.
- **Links.** `x.md#anchor` links become site links, `../path` links become
  GitHub links, `openapi.json` becomes the API reference at `/api`. A link the
  site can't map fails the build.
- **Diagrams.** A ` ```mermaid ` block is drawn as a diagram.
- **Check.** `site/check.py` checks generated pages, links, anchors, and local
  assets. CI builds under `/kivy-time/`, the project path on GitHub Pages.

The [public documentation site](https://shutdown57.github.io/kivy-time/) is
published by the `site` workflow after docs or site changes reach `main`.
Pull requests run the same build and check.

To set up publishing, select **GitHub Actions** as the source in **Settings →
Pages** and restrict the `github-pages` deployment environment to `main`. For
the first deployment or a retry, open **Actions → site → Run workflow** and
select `main`. After a successful run, use the deployment URL to open and
reload a nested docs page and an API operation. Check search, a Mermaid
diagram, `/kivy-time/sitemap.xml`, and the HTTP 404 response for a missing
page. To roll back, revert the docs or site change on `main` and let CI publish
the resulting build.

## Changing formats

- **On-disk format.** Bump `FORMAT_VERSION` (`manifest.rs`) and add a
  fixture: `cargo test -p kivy-time-core --test format make_fixture -- --ignored`
  writes `tests/fixtures/v<N>`.
- **HTTP API.** Regenerate `openapi.json` with `UPDATE_OPENAPI=1` (above).
- **Docs.** The docs test fails until the reference pages cover the change.

Rules for versions are in [versioning.md](versioning.md).
