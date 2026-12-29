# kivy-time: a temporal key/value database (Rust): complete plan, zero to v1.0

> Revision 2 (2026-12-05): checked against current best practice by four research reviews: storage/durability, concurrency/scheduler, protocols/security, and dependencies/time standards/tooling. Every finding is folded into the sections below; the "Research changelog" at the end lists what changed and why, with sources.

## Context
`kivy-time` is a long-running database service where **the value is a time**:
- `key → time (+ typed value)`, with a reverse sorted index `time → keys`
- when an entry's time arrives, the database fires **due events** to subscribers
- keys can repeat (simple rules or cron)
- it is built as a backend service for other projects, reached through a CLI, a Unix socket, HTTP and the Redis protocol, or embedded as a Rust crate

This plan covers the whole project, from an empty folder to a released, documented, tested, packaged v1.0. Every phase has tasks and a "done when" check, and nothing is left as "optional/later".

### Requirements
| # | Requirement | Where |
|---|---|---|
| R1 | Runs forever as a service | P8, P15 |
| R2 | key → time and time → keys | P3 |
| R3 | Time given or defaults to now | P2, P3 |
| R4 | Saved to disk using the fastest write method; memory first | P4, P12 |
| R5 | Reads and writes in parallel | P3, P5 |
| R6 | Nanosecond precision, as fast as possible | P2, P7, P16 |
| R7 | Many time formats (timestamps, UTC, zones, RFCs, TAI/GPS/JD…) | P2 |
| R8 | Repeats: simple + cron | P6 |
| R9 | Events when due (+ defer/snooze, ack) | P7, P10 |
| R10 | Connections: CLI, Unix socket, HTTP, Redis protocol, Rust crate | P8, P9, P11, P14 |
| R11 | Single and history key modes | P3 |
| R12 | Values: string/int/float/bool/json/bytes | P3 |
| R13 | Standard logging + config file | P1 |
| R14 | Usable as a service in other projects (packaging, docs, clients) | P14, P15 |

### Decisions
| Topic | Decision |
|---|---|
| Write throughput | Memory first: apply in RAM, publish the snapshot, reply. `write()` runs right away and a separate flusher does `fdatasync` (`async` default). `group`/`sync` can be chosen per request. A `durable_rev` watermark plus "wait until durable" is offered. |
| Consistency | Read-your-writes: the reply goes out only after the batch's snapshot is published. Single-key ops are linearizable while the process runs; `async` writes may be lost on a crash (bounded, see P4). Transactions are single-shard. |
| Revisions | etcd model: each shard has a `rev` that only grows; each key has `create_rev`, `mod_rev`, `version`. CAS compares `mod_rev`, which is never reused (no ABA). |
| Storage engine | `memory` (RAM index + WAL + snapshots, default) or `fjall` 3 (LSM, for data larger than RAM), chosen in config |
| Key modes | `single` or `history` (with retention), chosen per key |
| Values | `none|string|int|float|bool|json|bytes` per entry |
| Events | plain watch = best-effort, bounded per subscriber; durable subscriptions = at-least-once from a retained log, with ack/nack/backoff/claim/consumer groups; webhooks (Standard Webhooks); hooks; Redis pub/sub (plain) and Redis Streams-style reads (durable) |
| Clock | Time stored as POSIX time (`Nanos`, leap seconds not counted); events fire on `CLOCK_REALTIME`; lateness is also measured on `CLOCK_MONOTONIC` |
| Toolchain | Rust stable pinned in `rust-toolchain.toml` (updated each release); `rust-version = "1.95"` (minimum supported version, set by quick_cache); edition 2024; workspace `resolver = "3"` |
| Errors | `thiserror` in libraries, `anyhow` in binaries; one shared error-code table; HTTP errors use RFC 9457 Problem Details |
| License | MIT OR Apache-2.0 (dual). Dependency `imbl` is MPL-2.0 (allowed in deny.toml; using it as a library doesn't change our license) |
| CI / release | GitHub Actions; `dist` builds release binaries, `release-plz` handles versions and the changelog; Docker images on ghcr.io |
| Platforms | Linux x86_64 + aarch64 (glibc and musl). The precise scheduler needs Linux; other Unix systems build with a plain-sleep fallback |

---

## Architecture
```
 ┌──────────────────────────────────── kivy-time-server (tokio) ───────────────────────────────────┐
 │ frontends: Unix socket (binary) │ HTTP/JSON + SSE/WS │ RESP2/3 │ admin                      │
 │      auth · limits · request-id · access log · metrics · OTel (feature)                    │
 │                  │ requests (mpsc, recv_many)                ▲ events (Arc<Event>)          │
 │  ┌───────────────▼───────────────────────────────────────────┴─────────────────────────┐   │
 │  │ kivy-time-core                                                                            │   │
 │  │  Db ─ Router ─xxh3_64(hash-tag(key)) % N─► Shard[0..N]                               │   │
 │  │     each shard: dedicated writer THREAD · priority lane for Fired ops                │   │
 │  │                 WAL segments + flusher · snapshots · (vlog)                          │   │
 │  │     read view: ArcSwap<Snapshot{keys, by_time, due}> on imbl (lock-free, CoW)        │   │
 │  │  Engine trait: MemoryEngine (default) │ FjallEngine                                  │   │
 │  │  Scheduler thread: epoll(timerfd ABSTIME|CANCEL_ON_SET, eventfd) + short spin        │   │
 │  │  EventRouter: exact-key map + prefix trie → bounded per-subscriber queues            │   │
 │  │  Durable subs: cursors over the retained WAL · in-flight table · DLQ                 │   │
 │  └──────────────────────────────────────────────────────────────────────────────────────┘   │
 └─────────────────────────────────────────────────────────────────────────────────────────────┘
 kivy-time (CLI) ─socket─►     kivy-time-client (Rust; socket|http|embedded features)     any language ─HTTP/RESP─►
```

### Repository layout (final)
```
kivy-time/
  Cargo.toml  rust-toolchain.toml  deny.toml  rustfmt.toml  clippy.toml  typos.toml  justfile  .gitignore
  README.md  LICENSE-MIT  LICENSE-APACHE  CHANGELOG.md  CONTRIBUTING.md  SECURITY.md  plan.md
  dist-workspace.toml  release-plz.toml
  .github/workflows/  ci.yml  release.yml (generated by dist)  release-plz.yml  fuzz.yml  bench.yml  docker.yml
  crates/
    kivy-time-core/      src/{lib, time/, value, entry, rev, error, limits, keyid, engine/{mod,memory,fjall}, shard, router,
                         wal/{mod,frame,segment,writer,flusher,io_uring}, snapshot, vlog, manifest, fsutil,
                         schedule/{mod,cron,dst}, scheduler/{mod,linux,fallback}, events/{mod,router,subs,retain}, backup}.rs
    kivy-time-proto/     src/{lib, frame, handshake, codec, ops, error_codes}.rs
    kivy-time-server/    src/{main, config, logging, metrics, otel, auth, tokens, unix, http/{mod,routes,problem,sse,ws,idem},
                         resp/{mod,parser,cmds,compat,pubsub}, webhooks/{mod,ssrf,sign}, hooks, admin, shutdown}.rs
    kivy-time-cli/       src/{main, cmds/*, output, profile}.rs
    kivy-time-client/    src/{lib, socket, http, embedded}.rs            # features: socket, http, embedded
  fuzz/             fuzz_targets/{frame, handshake, resp, wal, snapshot, cron, time_parse, http_json}.rs
  tools/loadgen/    load generator for benches and soak
  tests/            e2e/  crash/  lin/ (linearizability)  soak/
  docs/             architecture.md protocol.md http.md openapi.json resp.md config.md formats.md
                    operations.md events.md cron.md durability.md tuning.md benchmarks.md security.md
  examples/         rust/ python/ node/ shell/
  deploy/           kivy-time.service  kivy-time-user.service  kivy-time.socket  Dockerfile  docker-compose.yml  kivy-time.example.toml
                    packaging/{PKGBUILD, nfpm.yaml}  grafana-dashboard.json
```

### Dependencies (versions checked 2026-12-05; check current docs with Context7 before first use)
| Area | Crates |
|---|---|
| runtime / data | tokio 1.54 (`recv_many`), arc-swap 1.9, **imbl 7** (feature `triomphe`), compact_str 0.10, smallvec 1.16, xxhash-rust 0.8 (`xxh3`), foldhash 0.2 (in-memory hasher), **crc32c 0.6**, bytes 1.12, memchr 2.8 |
| time | jiff 1.1 (features: `tzdb-bundle-always`) |
| system | libc 0.2, nix 0.32 (epoll, timerfd, eventfd, flock, statfs) or rustix 1.1, sd-notify 0.5 |
| HTTP / TLS | axum 0.8.9 (ws via `axum::extract::ws`, no direct tungstenite), tower-http 0.7, hyper-util (header timeouts), axum-server 0.9 (`tls-rustls`), rustls 0.23 (one crypto provider across the workspace: aws-lc-rs) |
| API docs | utoipa 6 + utoipa-axum 0.3 (spec generated from code) |
| serialization | serde 1, serde_json 1 (`raw_value`), toml 1.2 |
| CLI | clap 4.6 (derive, `CompleteEnv`), clap_complete 4.6, clap_mangen 0.3 |
| webhooks | reqwest 0.13 (rustls default, custom DNS resolver), hmac 0.13 + sha2 0.11, base64 |
| logging / metrics | tracing 0.1, tracing-subscriber ≥ 0.3.23, tracing-appender 0.2, tracing-journald 0.3, metrics 0.25 + metrics-exporter-prometheus 0.19; feature `otel`: tracing-opentelemetry 0.34 + opentelemetry-otlp 0.33 |
| storage | fjall 3.1 (feature `fjall`), io-uring 0.7 (feature `io-uring`) |
| allocator | mimalloc 3.7 (always on for musl builds; on glibc if benchmarks show it helps) |
| errors | thiserror 2, anyhow 1 |
| testing | proptest 1.12, loom 0.7, shuttle 0.9, stateright 0.31, fail 0.5 (failpoints), tempfile 3, assert_cmd 2, criterion 0.8, gungraun 0.20 (CI benches), croner 5 (dev-only, as a cron test oracle) |
| tooling | cargo-nextest, cargo-deny (also covers security advisories; no cargo-audit), cargo-llvm-cov, cargo-fuzz, cargo-semver-checks, cargo-shear, typos-cli, cargo-geiger, cargo-cyclonedx, cargo-auditable, dist, release-plz, just |
| **banned** | `im` (RUSTSEC-2026-0248 unmaintained, RUSTSEC-2023-0126 unsound), `crc32fast` for CRC32C (wrong polynomial), `rio` (RUSTSEC-2020-0021), `tokio-uring` (stale), `kanal` (stale) |

---

## Core definitions

### Time
- `Nanos(i64)` is **POSIX time** in nanoseconds since 1970-01-01T00:00:00Z. Every day is 86 400 s, and `23:59:60` cannot be stored. Covers 1677–2262. All arithmetic is checked.
- Parsing and formatting are built on `jiff` (`fmt::rfc2822`, `fmt::temporal` / RFC 9557, `strtime`, `fmt::friendly`). The tzdb is always bundled (`tzdb-bundle-always`), so zone lookups never depend on the host.
- Leap seconds:
  - the 28-entry table (1972 to 2017, TAI−UTC = 37 s, GPS−UTC = 18 s) is embedded as final
  - the 28th CGPM (Oct 2026) adopted Resolution 5: no leap seconds from 2027-05-20 (checked in P2, recorded in docs/formats.md), so no `leap-seconds.list` loader. Re-check the final BIPM text before v1.0.
  - `tai:` input that falls inside a leap second maps to `:59.999999999`
  - TAI/GPS conversion before 1972-01-01 is rejected (UTC had no whole-second offset then)
- Durations:
  - `h/m/s/ms/us/ns` are `SignedDuration` (exact time)
  - `d/w/mo/y` are `Span` (calendar units in the zone, so they respect DST)
  - "in 1d" across a DST change is tested

### Value
```rust
enum Value { None, Str(Arc<str>), Int(i64), Float(f64), Bool(bool), Json(Arc<RawValue>), Bytes(Arc<[u8]>) }
```
- JSON is checked once when written. Floats must be finite.
- In the memory engine, large values (≥ `vlog_threshold`, default 4KiB) live in the WAL and move into the value log at snapshot time (P12).

### Entry, key, revisions
```rust
struct Entry { time: Nanos, seq: u32, value: Value, state: EntryState }       // Pending | Fired | Silent
struct KeyEntry {
    id: KeyId,                       // u64, interned per shard; the time indexes store it instead of the key string
    mode: Mode,                      // Single | History { max_entries: Option<u64>, max_age: Option<Span> }
    entries: Entries,                // Single(Entry) | History(imbl::OrdMap<(Nanos, u32), Entry>)
    sched: Option<Box<ScheduleState>>, // schedule, template value, limits, catch_up, on_done, deferred_until (cold fields, boxed)
    create_rev: u64, mod_rev: u64, version: u64,   // etcd-style; mod_rev never reused
    created: Nanos, updated: Nanos,
}
```
- **Firing rule:**
  - an entry written with `time > now` is `Pending`
  - an entry with `time ≤ now` is `Silent`, unless `--fire` is given
  - `Pending` entries that are overdue after downtime are *missed*, and the `catch_up` policy decides what happens
- `single`: `set` replaces the entry. `history`: `set` / `append` adds an entry, and retention removes old ones.
- `get` returns the latest entry. Mode can only change `single → history`.

### Indexes (per shard, inside the snapshot; all `imbl`)
- `keys: imbl::HashMap<Key, Arc<KeyEntry>, foldhash>`
- `ids: imbl::HashMap<KeyId, Key>`: reverse lookup for the time indexes
- `by_time: imbl::OrdMap<(Nanos, KeyId, u32), ()>`: every entry
- `due: imbl::OrdMap<(Nanos effective, KeyId, u32), ()>`: `Pending` only; effective = `deferred_until` or the time
- Memory estimate (to be measured in P3): about 200–300 B per entry. A memory budget table goes in docs/tuning.md.

### Routing (part of the on-disk format, frozen)
- `shard = xxh3_64(hash_input, seed = 0) % N`, with N saved in MANIFEST
- **Hash tag** (Redis Cluster rule): if the key has `{` followed by a later `}` and the text between them isn't empty, only that text is hashed; otherwise the whole key is hashed

### Engine trait
```rust
trait Engine: Send + Sync {
    fn apply(&self, batch: &mut Vec<Op>) -> Result<Vec<OpResult>>;  // writer thread only
    fn view(&self) -> Arc<dyn View>;                                // lock-free snapshot
    fn durable_rev(&self) -> u64;  fn wait_durable(&self, rev: u64) -> impl Future<Output=Result<()>>;
    fn checkpoint(&self) -> Result<CheckpointInfo>;
    fn recover(dir: &Path, cfg: &EngineConfig) -> Result<Self> where Self: Sized;
}
trait View { get, history, at, range, next_due, keys(prefix, after, limit), events_since(rev), stats }
enum Op { Set, Append, Del, DelEntry, Cas, Txn(Vec<Op>), Defer, Fired(Vec<FiredItem>), Ack, Nack, Claim,
          SubCreate, SubDelete, RetentionSweep, BackupBarrier }
```

### Error model (shared by every protocol)
| Code | Meaning | HTTP | RESP | CLI exit |
|---|---|---|---|---|
| `NOT_FOUND` | key/entry/sub missing | 404 | `-NOTFOUND` | 3 |
| `CONFLICT` | cas `mod_rev` mismatch / mode conflict | 409 (412 when `If-Match` fails) | `-CONFLICT` | 4 |
| `INVALID_ARGUMENT` | malformed input | 400 | `-ERR` | 2 |
| `UNPROCESSABLE` | well-formed but invalid (bad cron, CROSS_SHARD txn) | 422 | `-ERR` / `-CROSSSHARD` | 2 |
| `UNSUPPORTED_MEDIA` | wrong content type | 415 | n/a | 2 |
| `TOO_LARGE` | key/value/batch over limit | 413 | `-TOOLARGE` | 2 |
| `UNAUTHENTICATED` | missing credentials | 401 | `-NOAUTH` | 5 |
| `WRONG_CREDENTIALS` | bad token | 401 | `-WRONGPASS` | 5 |
| `FORBIDDEN` | scope missing | 403 | `-NOPERM` | 5 |
| `RATE_LIMITED` | per-token rate limit | 429 + Retry-After | `-ERR rate limited` | 6 |
| `OVERLOADED` | backpressure / connection limit | 503 + Retry-After | `-OVERLOADED` / `-ERR max number of clients reached` | 6 |
| `UNAVAILABLE` | shutting down / recovering / storage failed | 503 | `-LOADING` | 6 |
| `TIMEOUT` | request deadline exceeded | 504 | `-ERR timeout` | 7 |
| `INTERNAL` | bug | 500 | `-ERR internal` | 1 |
- HTTP body format: `application/problem+json` with `type, title, status, detail, code, request_id` (RFC 9457).

### Limits (configurable; checked **before** allocating)
- key ≤ 1KiB UTF-8, no control characters; value ≤ 1MiB; txn ≤ 1000 ops; batch ≤ 10k ops; `limit` query param ≤ 10k
- socket frame ≤ 16MiB (announced in the handshake); RESP bulk ≤ value limit, multibulk ≤ 1M items, inline command ≤ 64KiB, query buffer ≤ 1GiB per client
- HTTP body ≤ 8MiB, headers ≤ 16KiB, header read timeout 10s
- per listener ≤ 10k connections, separate cap for streaming connections
- per token: subscriptions, webhooks and watch filters capped
- history keys have no retention by default (docs warn to set it); a total memory budget gives `OVERLOADED` for writes when exceeded

### Data directory and file formats
```
<data_dir>/                    default $XDG_DATA_HOME/kivy-time or /var/lib/kivy-time (systemd StateDirectory)
  LOCK                         flock; one server per data dir
  MANIFEST                     written as tmp + fsync + rename + dir fsync
                               {format_version, compat/ro_compat/incompat feature flags, shards, engine,
                                hash = xxh3_64/seed0, last_writer_version, created}
  shard-<i>/wal/<seq>.log      segments (64MiB), zero-filled in advance or recycled; NOCOW directory on btrfs
  shard-<i>/snap/<rev>.snap    header + CRC'd chunks + footer {rev, count, file checksum}; keep 2
  shard-<i>/vlog/<seq>.vlog    large values (memory engine)
  quarantine/                  bytes cut from a torn WAL tail, kept for inspection
  fjall/                       when engine = fjall
```
- Every file starts with: `magic "KIVY"` (`"LOOP"` before the rename, still read), kind, format_version, shard, segment seq, and a random per-file salt.
- **CRC32C** (Castagnoli, `crc32c` crate) on every record. It covers the length field too, and the segment seq + salt, so stale frames in recycled segments are rejected.
- Unknown `incompat` flags → refuse to start. Unknown `ro_compat` flags → read-only. Older `last_writer_version` with a newer format → refuse (no downgrade). Shard count mismatch → refuse, with a hint to run `reshard`.
- **fsync rules (fsutil.rs, used everywhere):**
  - file created / renamed / deleted → fsync the parent directory before the operation counts as done
  - never close an fd with writes that haven't been synced
  - an fsync error is never retried (see P4)

---

## Phases
Each phase lists **Tasks** and **Done when**. Write the tests first, then the code. CI must pass before the next phase. After each phase: update docs and CHANGELOG (through release-plz), commit, and tag `v0.<phase>.0`.

### P0: Repository and tooling
- Workspace setup:
  - workspace `Cargo.toml`: `resolver = "3"`, `[workspace.package]` (edition 2024, rust-version 1.95, license), `[workspace.dependencies]`
  - `[workspace.lints]`: `unsafe_code = "deny"` (allowed per module only in `scheduler/linux`, `wal/io_uring`, `fsutil`), `unsafe_op_in_unsafe_fn`, clippy pedantic subset
  - every crate sets `[lints] workspace = true`
- Config files: `rust-toolchain.toml` (stable + rustfmt, clippy), `rustfmt.toml`, `.gitignore`
  - `deny.toml`: advisories, bans (the banned list above), licenses (MIT, Apache-2.0, BSD, ISC, Unicode-3.0, Zlib, MPL-2.0)
- Crate stubs that compile: kivy-time-core, kivy-time-proto, kivy-time-server, kivy-time-cli (binary `kivy-time`), kivy-time-client.
- Project files: README, LICENSE-MIT, LICENSE-APACHE.
- `justfile`: `ci`, `lint`, `test` (nextest + `cargo test --doc`), `deny`. Each later phase adds its own recipes (`cov`, `fuzz`, `bench`, `e2e`, `crash`, `release-dry`).
- `ci.yml`, run on push and PR: fmt, clippy `-D warnings`, nextest + doctests on x86_64 and `ubuntu-24.04-arm`, `cargo deny check`, an MSRV 1.95 build.
- Moved to P15 (rev 3): dist, release-plz, semver-checks, SBOM/auditable/attestations, typos, cargo-shear, llvm-cov, musl test job, CONTRIBUTING, SECURITY, CHANGELOG.
- **Done when:** CI passes on the first push; `just ci` works locally.

### P1: Configuration, logging, metrics, tracing
**Configuration** (`config.rs`):
- TOML, `serde(deny_unknown_fields)`, defaults for everything
- priority, highest first:
  1. CLI flags
  2. `KIVY_TIME_<SECTION>_<KEY>` env vars
  3. `--config`
  4. `$XDG_CONFIG_HOME/kivy-time/kivy-time.toml`
  5. `/etc/kivy-time/kivy-time.toml`
  6. defaults
- the loader takes an **env map as input**, so tests never call `std::env::set_var` (which is `unsafe` in edition 2024)
- sections:
  - `[server]`, `[storage]`, `[durability]`, `[limits]`, `[time]` (default_tz)
  - `[scheduler]` (spin_window ≤ 50µs, realtime_priority, cpu, late_warn_threshold, catch_up_default)
  - `[unix]` (path, mode, group, peer_uids)
  - `[http]` (bind, tls_cert, tls_key, cors_origins, allowed_origins for WS)
  - `[resp]` (bind, tls_cert, tls_key)
  - `[auth]` (tokens: name, sha256 hash, scopes, key-prefix scopes, rate limit)
  - `[webhooks]` (allow_private, allow_hosts, https_only, retry schedule)
  - `[hooks]`, `[events]` (replay window, subscriber queue size)
  - `[log]`, `[metrics]`, `[otel]`
- `kivy-time config print-default | check [path] | show` (secrets hidden)
- live reload on SIGHUP / `POST /v1/admin/reload`:
  - log filter, tokens, webhooks, hooks, limits, snapshot interval, durability default
  - TLS certificates (`RustlsConfig::reload_from_pem_file`)
  - settings that need a restart log a `warn`

**Logging** (`logging.rs`):
- `tracing-subscriber` ≥ 0.3.23 (≥ 0.3.20 fixes RUSTSEC-2025-0055 log injection) with a reloadable `EnvFilter`
- levels trace/debug/info/warn/error, per-module filters, `RUST_LOG` override
- formats:
  - `text`: colored only on a TTY; honours `NO_COLOR`
  - `json`: one object per line with `ts` (RFC 3339 ns), `level`, `target`, `msg`, fields, `span`, `request_id`, `trace_id`
- outputs: stdout/stderr, rolling files (non-blocking), journald
- panic hook logs panics; access log (`target=access`) and slow-op log, each can be turned on and off
- secrets never logged; values logged only at trace, and cut short; query-string tickets removed from access logs
- what each level covers:
  - `error`: WAL write/fsync failure (shard stopped), snapshot failure, corruption detected, webhook dead-letter, panic
  - `warn`: backpressure stalls, slow fsync, late events, retries, auth failures, settings that need a restart, catch-up, missing realtime capability, io_uring fallback, btrfs detected without NOCOW
  - `info`: startup (version, config summary, filesystem type), listeners, recovery stats, snapshot/compaction/backup, reload, shutdown
  - `debug`: request summaries, batch/flush timings, scheduler wakeups, deliveries
  - `trace`: frames, WAL encoding, values (cut short)

**Metrics** (`metrics.rs`):
- Prometheus naming:
  - `kivy_time_` prefix, `_total` on counters, base units (`kivy_time_event_lateness_seconds`, `kivy_time_fsync_duration_seconds`)
  - **no key names in labels**
- every metric defined in one place and listed in docs/operations.md

**Tracing export**: feature `otel` (OTLP exporter). W3C `traceparent` is read from HTTP requests and sent on webhooks.

**Built in P1 (rev 3):** `kivy-time-server` is a library and the single `kivy-time` binary (kivy-time-cli) dispatches to it. Sections `[server] [storage] [durability] [limits] [time] [scheduler] [log] [metrics]`; CLI overrides are `--set section.key=value`. `kivy-time time now|convert` also exists already (it only needs P2). **Moved to the phase that first needs them:** `[unix]` and `serve` → P8; `[http] [resp] [auth]`, `/metrics` serving, OTel + `traceparent`, hiding secrets in `config show` → P9/P11; `[webhooks] [hooks] [events]` → P7/P10; SIGHUP/admin reload wiring and "needs restart" warnings → P8 (`Logging::set_filter` exists and is tested). `promtool` isn't installed, so a unit test enforces the naming rules instead; add a promtool CI step when `/metrics` is served (P9).

**Done when:**
- config priority tests (with the env map), unknown key rejected, `print-default` passes `check`
- log JSON parses, filter reload works, secrets hidden
- metric names pass `promtool check metrics`

### P2: Time module (`kivy-time-core/src/time/`)
**Types:** `Nanos`, `Precision` (ns, µs, ms, s, minute, hour, day, month, year), `TimeRange` (half-open).

**Parse**, auto-detected, in a fixed and documented order:
- unix integer (unit chosen by suffix, by `--unit s|ms|us|ns`, or by digit count), `@sec.frac`
- RFC 9557 (`[Zone]`, `-00:00` = unknown local offset), RFC 3339
- ISO 8601 extensions: week dates `2026-W49-6`, ordinal dates `2026-339`
- RFC 5322 (formerly 2822)
- date-only / time-only, resolved in `--tz` or `default_tz`
- relative, via jiff `friendly` plus `now/today/tomorrow/yesterday`: `+10m`, `in 2h 30m`, `3d ago`
- `strptime` with `--input-format`
- scale prefixes:
  - `tai:`, `gps:` (seconds since the GPS epoch, or `gps:WEEK,SOW` with the full week number, never modulo 1024; a 10-bit week can't be detected, so docs say the week must be the full count)
  - `jd:`, `mjd:` (UTC/POSIX scale), and `jd:tt:` / `mjd:tt:` (TT = TAI + 32.184 s)

**Format:**
- `ns|us|ms|s`, `rfc3339[:digits]`, `rfc9557`, `rfc5322`, `iso-week`, `iso-ordinal`
- `local` (`--tz`), `strftime:<pattern>`
- `tai`, `gps` (seconds and week/SOW), `jd`/`mjd` and their `:tt` variants:
  - JD = POSIX days + 2440587.5, MJD = JD − 2400000.5
  - printed as integer day + fraction computed from integer nanoseconds of the day; never through f64
- `relative`, and `all`

**Behaviour:**
- precision-aware parsing turns into a half-open range: `2026-12-06T07:00` → `[07:00, 07:01)`
- leap-second table and pre-1972 behaviour as defined in Core → Time
- BIPM CGPM-2026 result recorded in docs/formats.md (done in P2)

**Done when:**
- table tests for every format; proptest round-trip at nanosecond precision
- DST gaps and overlaps in America/New_York, Europe/Berlin, Asia/Tehran
- leap-second boundaries (2016-12-31T23:59:60 TAI ↔ POSIX), GPS week rollover dates
- JD/MJD exactness, "in 1d" across DST
- fuzz target `time_parse`: a proptest "never panics" test stands in for now; the cargo-fuzz target is added with the others in P16

### P3: In-memory engine and lock-free reads (`engine/memory.rs`, `entry.rs`, `keyid.rs`, `rev.rs`)
**Snapshot:**
- `Snapshot { keys, ids, by_time, due, rev }` on `imbl`, behind `ArcSwap`
- the writer applies a batch, then `store`s one snapshot, and **only then** replies (read-your-writes)

**Reads:**
- `arc_swap` `load()` guards only for short point reads
- `load_full()` for range scans, pagination and snapshot streaming
- `Cache` in the scheduler

**Ops** (revisions follow etcd):
- set, append, get, history (range, limit, reverse, cursor)
- del, del-entry, cas (by `mod_rev`, optional expected value)
- txn (single shard, all-or-nothing)
- at, range, next_due(n), keys(prefix, after, limit), exists, stats

**Retention:** applied on write, plus a `RetentionSweep` op per shard every second.

**Hot path:**
- `KeyId` interning, cold fields boxed, values shared through `Arc`
- one snapshot publish per batch, reused batch vectors

**Built in P3 (rev 3), and how it differs from the text above:**
- `keys` is an `imbl` hash map (foldhash, random seed). A separate `OrdSet<Key>` serves `keys(prefix, after, limit)` and changes only when a key is created or deleted, so the key cursor is simply the last key. `ids` is a hash map too.
- Updates edit the key in place (`get_mut` + `Arc::make_mut`), which takes one traversal.
- There is no `Engine` trait yet, because there is only one engine. `MemoryEngine` + `Reader` + `Snapshot` are concrete, and the trait comes with fjall (P12).
- Cas is a `Txn` with one `ModRev` condition (`Op::cas`), so there is one mechanism. A txn rolls back by restoring an O(1) snapshot clone.
- Values in `max_age` retention are exact nanoseconds, not a `Span`.
- Retention never removes the entry being written, and a key whose last entry goes is deleted.
- loom is replaced by real-thread tests, because arc-swap isn't loom-instrumented: 16 readers check every index invariant during writes, and a cross-thread test checks read-your-writes.
- Measured numbers are in docs/benchmarks.md:
  - `get` takes 228 ns at 1M keys
  - one writer does 329K worst-case random updates per second at shard size, so 16 shards give at most about 5.3M/s; confirm in P5
  - memory is about 450 B/entry
  - `rpds` was not compared

**Done when:**
- unit tests per op × mode
- proptest state-machine test against a `BTreeMap` model
- `loom` model of the publish → reply → read path (read-your-writes)
- 16-reader / 1-writer concurrency test: the indexes always agree
- **criterion benches here (not later):** get < 1µs; apply throughput; memory per entry at 1M/10M entries (imbl vs rpds noted). If the 2–5M/s write target is out of reach, record it and tune batch size and layout before P4.

### P4: Persistence: WAL, flusher, snapshots, recovery (`wal/`, `snapshot.rs`, `manifest.rs`, `fsutil.rs`)
**Threads:**
- each shard writer is a **dedicated `std::thread`** fed by `tokio::sync::mpsc` (`blocking_recv_many`)
- fsync never runs on tokio worker threads
- a separate flusher thread per shard does `fdatasync`

**Frame:**
```
[u32 len][u32 crc32c(len‖rest)][u8 ver][u8 op][u32 seg_seq][u64 rev][u64 request_ts][payload]
```
- payload: little-endian, hand-written codec; key, time, seq, value_type + bytes, optional schedule/limits
- a zeroed header, a `seg_seq`/salt mismatch, or a bad CRC means **end of log** candidate (see Recovery)

**Segments:**
- 64MiB
- new segments are **zero-filled in the background** (or recycled old ones), not `fallocate`, so writes don't keep converting unwritten extents
- the next segment is prepared ahead of time, and its directory entry fsynced before its first acknowledged write
- **btrfs** (detected with `statfs`): set `chattr +C` (NOCOW) on the empty `wal/` directory when it is created (same as systemd-journald). Never on snap/vlog. Warn when NOCOW can't be applied. Documented in durability.md, including that btrfs snapshots/reflinks make files CoW again for a while.

**Write path (leader/follower group commit, no fixed timer):**
1. the writer drains up to `batch_max` ops (`recv_many`), applies them, publishes the snapshot
2. encodes into a reusable buffer and calls `write()` **right away**
3. then replies according to durability:
   - `async`: reply now
   - `group` / `sync`: wait until the flusher's `durable_rev` ≥ the batch rev
4. the flusher loops: `fdatasync`, advance `durable_rev`, wake the waiters. Writes that arrive during an fsync become the next sync's batch, so fsyncs naturally pipeline with writes.

Rules around the write path:
- `async` bound: the flusher runs at least every `flush_interval` (1ms default)
  - writers stall when unsynced bytes > `max_unflushed` (64MiB) or unsynced age > `max_unflushed_age` (100ms) (Redis-style)
  - **documented loss bound**: up to `max_unflushed_age` on power loss; nothing on a process crash, because `write()` already handed the data to the kernel
- `durable_rev` is exposed through `wait_durable`, per-request `--durability`, and `kivy-time admin flush`
- durable subscriptions and webhooks deliver only events with rev ≤ `durable_rev`, so no event is ever delivered for a write that later disappears

**Disk errors:**
- `write()` error (ENOSPC/EIO before any fsync):
  - `ftruncate` back to the last good offset, or move to a new segment
  - the batch fails with `UNAVAILABLE`, and writes are refused until space returns
  - reads keep working
- **`fdatasync` error = fatal for that shard** (fsyncgate):
  - never retry
  - every pending `group`/`sync` waiter fails
  - the shard goes read-only (`UNAVAILABLE`), logs at `error`, and the process exits with a distinct code so systemd restarts it and recovery rebuilds from disk
  - documented: under `async`, readers may have seen writes that recovery won't contain

**Snapshots:**
- triggered every `snapshot_interval` or after N MiB of WAL
- streamed from a `load_full()` view on a background thread, with `sync_file_range` to smooth writeback
- format: header → CRC'd chunks → footer `{rev, count, xxh3 checksum}`; only a valid footer makes it usable
- tmp file → fsync → rename → dir fsync
- **WAL retention:** keep segments back to the **oldest retained snapshot** *and* the oldest durable-subscription cursor / replay window (P7). Delete only after the new snapshot is durable, then fsync the directory.

**Recovery:**
1. check LOCK, then MANIFEST (feature flags, version)
2. load the newest snapshot with a valid footer, falling back to the older one (possible because WAL is retained back to it)
3. replay the WAL in parallel per shard
4. check rev continuity: the snapshot rev + 1 must equal the first replayed rev, with no gaps
5. handle a bad record:
   - **torn tail**: the bad record is followed only by EOF or zeros in the last segment. Copy the bytes to `quarantine/`, truncate, log a `warn`.
   - **corruption in the middle**: valid frames come after the bad one, or later segments exist. **Refuse to start** with a precise report, unless `--wal-recovery=point-in-time|skip-corrupted` is given (RocksDB modes).

**Tools:** `kivy-time admin verify` (offline check of every file) and `kivy-time admin flush`.

**Done when:**
- **power-loss tests with LazyFS** (FUSE; drops data that was never fsynced), no VM needed:
  - `group`/`sync`: zero acknowledged writes lost
  - `async`: loss ≤ `max_unflushed_age`
  - zero corrupt states
- **SIGKILL tests** (200 runs per mode): no loss at all, because `write()` already happened
- **failpoints** (`fail` crate) before/after write, fsync, rename, unlink, dir-fsync:
  - fsync EIO → shard stops, restart recovers
  - EIO on the second fsync after a first success
  - ENOSPC on write
- corruption tests: torn tail is truncated, middle bit flip refuses to start, stale frame in a recycled segment is rejected
- optional root-only test with `dm-log-writes` on a loop device, replaying every crash point
- recovery ≥ 1M records/s

**Built in P4 (rev 3), and how it differs from the text above:**
- Files: `wal.rs` (segments, frames, flusher), `snapshot.rs`, `manifest.rs`, `fsutil.rs`, `codec.rs` (op and key-entry encoding), `store.rs` (one durable shard: open/recover, apply, snapshots, retention, `verify`).
- **Order is apply → `write()` → publish**, not publish → write. A failed `write()` restores the O(1) pre-batch snapshot, so readers never see a write that isn't in the log. Instead of `ftruncate`, the failed range is overwritten with zeros (segments are zero-filled, so it just becomes free space again).
- **The old segment is fdatasynced at rotation**, so a torn tail can only be in the last segment that holds data.
- Frame CRC is CRC32C over `salt‖len‖rest`. The salt is random per segment and lives in the segment header, not in each frame. Only state-changing ops are logged, one frame per op (a txn is one frame), with the batch's timestamp, so replay is deterministic. `next_id` is saved in snapshots.
- Segments are zero-filled by a one-shot background thread that is joined at rotation. No recycling, so there is no "stale frame in a recycled segment" test; the salt check covers stale bytes anyway.
- The writer thread is still called directly (`Store::apply`). Feeding it from a tokio mpsc moves to P5, together with the server wiring of `[storage]`/`[durability]` config and the `--wal-recovery` flag (`RecoveryMode` exists in core).
- `Durability::wait` blocks; the async bridge comes with P5. `sync` currently behaves like `group`.
- The torn tail is zeroed in place after it is copied to `quarantine/`, rather than truncated, since files are preallocated. `point-in-time` and `skip-corrupted` write a snapshot right after recovery, so bad records are never read again.
- `fdatasync` failure stops the shard (all writes `UNAVAILABLE`, waiters fail). Exiting with a distinct code is the server's job (P5/P8).
- `sync_file_range` is not used for snapshots. `kivy-time admin flush` moves to P8 (it needs a running server); `kivy-time admin verify` is done.
- Replay is sequential per shard (parallel across shards comes with P5) and runs at 2.66M records/s (docs/benchmarks.md).
- Tests:
  - SIGKILL: the test binary re-runs itself as the writer; 200 runs per mode passed (`KIVY_TIME_CRASH_RUNS=200`), CI runs 40
  - failpoints: write ENOSPC, fsync EIO after a success, snapshot rename, dir fsync, WAL unlink
  - corruption: torn tail, middle bit flip in all three modes, a bad newest snapshot
- **Not done: LazyFS power-loss tests**, because LazyFS isn't installed here. `dm-log-writes` was not attempted (optional, needs root).

### P5: Sharding and parallel writes (`router.rs`, `shard.rs`)
**Shards:**
- `N` shards (default = CPU cores, saved in MANIFEST), routed with the frozen hash and hash-tag rule
- one writer thread + one flusher thread + WAL per shard

**Cross-shard reads:**
- `at` / `range` / `next_due` / `keys` merge across shards
- **cursor = the last returned sort tuple** `(time, key, seq)` (or the key for `keys`), encoded as opaque base64
- each shard seeks strictly past the cursor in its current snapshot
- guarantee (like Redis SCAN): entries present for the whole scan are returned exactly once; concurrent inserts may or may not appear

**Transactions:** single-shard only, otherwise `UNPROCESSABLE/CROSS_SHARD`. Hash tags are documented.

**Reshard:** `kivy-time admin reshard --shards M` runs offline, writes into a staging dir, verifies checksums, then swaps it in with fsynced renames.

**Done when:**
- proptest: merged queries equal the single-shard model; pagination returns no duplicates or gaps for stable data
- write throughput scales close to linearly up to the core count
- reshard checksum equality

**Built in P5 (rev 3), and how it differs from the text above:**
- Files: `router.rs` (hash-tag rule, `shard_for`), `shard.rs` (`Db`, writer threads, `View` with merged reads), `reshard.rs`. Server wiring: `kivy-time-server/src/db.rs` maps `[storage]`, `[durability]` and `[limits]` to core settings.
- Each writer is a `std::thread` fed by a bounded `tokio::sync::mpsc` (`blocking_recv_many`, up to 4,096 requests per batch). `Group`/`Sync` replies wait without blocking the writer: the reply is handed to the flusher (`Durability::on_durable`), which sends it after the covering fsync. `Db::submit` is async; `submit_blocking` is for tests and the CLI.
- `range` and `next_due` now order by `(time, key, seq)` on every shard (entries that share a timestamp are sorted by key; a `ponytail:` note marks the cost). The cursor is the typed `(time, key, seq)`; base64 encoding is a frontend job (P8). The old key-id cursor is gone.
- Merging is concat + sort (`ponytail:` note; a k-way merge if pages get big).
- `storage.shards = 0` means: keep the directory's count, or the CPU count for a new one.
- Reshard rolls forward: once `reshard.tmp/COMPLETE` exists, `DataDir::open` finishes an interrupted swap; before that it discards the staging dir. New shards start at the highest old revision.
- `--wal-recovery` waits for the server binary (P8); `RecoveryMode` is wired through `kivy_time_server::db::open`.
- **Throughput** (docs/benchmarks.md): the "5.3M/s over 16 shards" estimate from P3 did not hold, because per-thread speed falls as more cores share memory bandwidth. What matters is ops per publish: the bare engine goes from 1.36M/s (1K-op batches) to 3.86M/s (64K-op batches) on 16 threads. With deep client queues the full path does 2.57M/s on tmpfs and 1.62M/s steady on this SATA SSD at 16 shards; it scales linearly to 4 shards. The disk gap is mostly segment zero-fill (twice the bytes written); segment recycling is the upgrade path.
- Bug found and fixed: relative data-dir paths panicked in `create_dir_durable`.

### P6: Schedules and cron (`schedule/`)
**Schedule types:**
- `Schedule::{Every(SignedDuration), Calendar(Span, Tz), Weekdays(DaySet, Time, Tz), Cron(CronExpr, Tz)}`, each with `next_after(anchor, after)`
- `Every` is exact elapsed time, anchored to the first due time

**Cron parser** (own, built on jiff):
- 5 or 6 fields; syntax `* , - /`, names, `L`, `LW`, `nL` (last weekday n), `W`, `#`, `?`
- macros: `@yearly @annually @monthly @weekly @daily @midnight @hourly`
- errors give exact positions; the anchor's sub-second offset is kept
- **day-of-month / day-of-week:**
  - without `?`: Vixie OR rule when both fields are restricted (a field starting with `*`, e.g. `*/2`, counts as unrestricted, matching Vixie)
  - with `?`: Quartz semantics

**DST rule** (spelled out in docs/cron.md):
- **fixed-time jobs** (minute and hour fields are literal values):
  - a time inside a skipped hour fires once, at the first instant after the jump; several skipped occurrences collapse into one
  - in a repeated hour, the job fires on the first occurrence only
- **wildcard/interval jobs** (`*` or a step in minute/hour, `@hourly`): follow real UTC time, so they fire in both copies of a repeated hour and nothing is skipped
- `Calendar` keeps the wall-clock time. Its ambiguous times resolve with jiff `Compatible`, adjusted to the rule above.

**Behaviour:**
- limits (`until`, `count`), `catch_up` (one/all/skip)
- `single` mode moves the entry forward; `history` mode appends an entry using the template value
- `kivy-time cron explain "<expr>" [--tz] [--next 10]`

**Done when:**
- table tests: DST in 3 zones (fixed vs wildcard), Feb 29, `L/LW/15W/5L/MON#2`, DOM/DOW OR quirk, `*/7` seconds, year rollover
- proptest: strictly increasing, and every occurrence matches
- **differential test against `croner` (dev-dependency)**, with intended differences listed
- fuzz target `cron`

**Built in P6 (rev 3), and how it differs from the text above:**
- Files: `schedule/mod.rs` (`Schedule`, `next_after`, `Limits`, `upcoming`, `catch_up`) and `schedule/cron.rs` (parser, matcher, `next_civil`). All pure functions over `Nanos` and jiff.
- `Weekdays` takes a weekday bitmask and a `civil::Time`, and runs as a fixed-time cron job internally.
- The DST rule works one UTC-offset segment at a time: search wall-clock times under the current offset; if the match lies past the next transition, either fire at the transition (fixed-time job, time skipped by a forward jump) or continue from it. For fixed-time jobs, the second copy of a repeated hour is skipped.
- "Fixed-time" = minute and hour made only of numbers or lists of numbers; the second field is ignored. croner's default counts only single values, so lists differ in a gap (documented in docs/cron.md).
- `L` alone in day-of-week is an error (write `6`/`SAT`); ranges can't wrap.
- `catch_up(…, policy)`: `All` fires at most `CATCH_UP_MAX` (1,000), keeping the newest; `count` counts fires, not skipped occurrences.
- **Moved to P7**: storing a schedule on a key (op, codec, snapshot fields), and "single moves the entry forward / history appends the template value". Both happen when an entry fires, and the fire op is P7's.
- Tests: tables (parse errors with positions, `*/7` seconds, year rollover, Feb 29, `L/LW/15W/1W/31W/5L/MON#2`, the OR quirk and the `*`-prefix AND rule, `?`), DST in New York, Berlin and Sydney (fixed vs wildcard, collapse, starting inside the second copy), Calendar month clamping and DST, Every, Weekdays, catch-up; proptests: strictly increasing, every occurrence matches, nothing skipped in UTC (checked second by second); a never-panics proptest stands in for the `cron` fuzz target (cargo-fuzz in P16); **differential against croner 5** (jiff feature) in UTC and around DST changes. A planted bug in each of `W` handling and the gap rule was caught.

### P7: Scheduler and events (`scheduler/`, `events/`)
**Scheduler thread** (Linux):
- `epoll_wait` on two fds:
  - a `timerfd` (`CLOCK_REALTIME`, `TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET`) armed at `due − spin_window`
  - an `eventfd` that the writers signal when a new head is earlier
- after the timer fires, spin on `clock_gettime` until due (spin_window ≤ 50µs)
- `ECANCELED` from the timerfd means the clock was set: re-peek and re-arm
- `PR_SET_TIMERSLACK = 1` (0 means "reset to default")
- optional `SCHED_FIFO` + CPU pinning; docs/tuning.md covers:
  - `isolcpus=domain,managed_irq,N nohz_full=N rcu_nocbs=N`, `irqaffinity`
  - the 6.12+ fair-server behaviour, so a spinning FIFO task gets throttled on shared CPUs
  - PREEMPT_RT (mainline since 6.12)
- other platforms: a fallback scheduler with a plain sleep, announced at startup

**Firing:**
- pop **everything ≤ now** from every shard's `due` head in one pass (`arc_swap::Cache`)
- group by shard and send **one batched `Fired` op per shard** through the writer's **priority lane**, which is drained before normal ops
- events are created only **after** the `Fired` op is applied: `Due{id:(shard,rev), key, seq, time, value, fired_at, late_by_ns, missed, delivery_count, request_id}`
- the fire decision's lateness is recorded on `CLOCK_REALTIME`, with `CLOCK_MONOTONIC` alongside. Delivery latency is a separate metric.

**Event routing (plain watch):**
- an `EventRouter` with an exact-key map plus a prefix trie (and glob / time-range filters checked after)
- delivers `Arc<Event>` into a **bounded queue per subscriber**
- when a queue overflows: a `lagged{n}` notice, then disconnect (or skip ahead, chosen per subscriber)
- no global broadcast

**Retained event log:**
- events are rebuilt from the WAL (`events_since(rev)`); the replay window is set by `[events] replay_window` (time / bytes)
- plain watch resume (`Last-Event-ID`, `--from-rev`) works inside the window; outside it the subscriber gets `reset`

**Durable subscriptions** (designed after NATS JetStream / Redis Streams):
- `SubCreate{name, filter, ack_wait, max_inflight, max_deliveries, backoff: [1s,5s,30s,5m], ordered_per_key, deliver: all|new|from(rev|time)}`
- state: cursor + in-flight table, persisted through the WAL; one source of truth (no `subs/` dir)
- WAL segments are kept until every sub's cursor has passed them (Kafka-style), and lag is shown in metrics
- operations:
  - `ack(id)`, `nack(id, delay?)`, `claim(sub, consumer, min_idle)` (like XAUTOCLAIM), consumer groups (several workers per sub)
  - after `max_deliveries` → DLQ; `subs dlq list|replay|purge`
- the event id `(shard, rev)` is also the **idempotency key** receivers should deduplicate on
- ordering: per key it is guaranteed only with `ordered_per_key = true` (in-flight limit of 1 per key); otherwise none after redelivery (documented)
- only events with rev ≤ `durable_rev` are delivered

**Other commands:** `defer key dur|time`, `subs list|show|delete`.

**Startup:** overdue `Pending` entries go through the `catch_up` policy in **batched** `Fired` ops (same path as above), and a summary is logged at `warn`.

**Done when:**
- lateness test with 10k events at random nanosecond times, recording p50/p99/max (target **p99** < 50µs stock; max is reported, not promised)
- burst test: 100k entries at the same nanosecond
- clock-jump test (test-only clock source; no VMs)
- `loom` models of the wake / re-arm race; `shuttle` randomized tests of writer + scheduler + router
- `stateright` model of ack / nack / claim / redelivery
- crash during in-flight events → redelivered; each acked exactly once
- replay-window `reset` test, slow-subscriber overflow test

**Built in P7a (rev 3): scheduler, firing, plain watch.** P7 is split: P7a (this) and **P7b** (retained event log, `events_since`, resume / `reset`, durable subscriptions with ack / nack / claim / groups / DLQ, WAL retention by sub cursors, the `stateright` model, crash-redelivery test, `subs` commands).
- Files: `scheduler.rs` (Linux and fallback in one file), `events.rs` (event, router, subscription), `schedule/spec.rs` (`ScheduleSpec`: `every 10s`, `calendar 1 month`, `weekdays mon-fri 09:00`, cron; plus a zone).
- Moved from P6: `Op::Repeat` stores a `Repeat` on the key (spec, limits, catch-up, anchor, fired count, template value, and **the one pending entry it owns**). Only that entry advances the schedule; other pending entries fire as one-offs. A plain `set` removes the schedule (the owned history entry goes silent); deleting the owned entry stops it. Kept in the WAL and snapshots.
- `Op::Fire { items, catch_up, at }`: `at` is the scheduler's decision time and is used as "now" (deterministic replay, test clock). Stale items (entry changed since the peek) are skipped. While running, a late repeating key fires once and reports the passed occurrences in `missed`.
- Event id is `(shard, rev, idx)`: one `Fire` op fires many entries under one rev.
- Priority lane: a mutex-protected `Vec<Request>` that the writer drains before each batch, plus an empty `try_send` nudge, so the scheduler never blocks on a full queue. The scheduler waits for every shard's reply before the next pass (no in-flight tracking; `ponytail:` note).
- Wake protocol: `armed = MAX` before peeking, the deadline after; writers publish, then compare their head with `armed`; SeqCst fences on both sides. **Instead of loom/shuttle**: a stress test (4 writers adding entries 1–20 ms ahead while the scheduler is armed 10 s out) that fails when the writer's signal is removed (checked). loom/shuttle models → P16 with the fuzz targets.
- Router: exact map + prefix map with the distinct prefix lengths (not a trie; same lookups per key). Glob / time-range filters → P9 with the HTTP filter syntax. One mutex over the table (`ponytail:` note).
- `DbConfig.scheduler: None` by default (tools and tests); the server sets it from `[scheduler]`. `realtime_priority` (`SCHED_FIFO`) is not applied yet: rustix has no `sched_setscheduler`; it logs a warning. Monotonic lateness alongside realtime, `request_id` in events, and metrics → P9 (`/metrics`) / P8 (requests).
- **Moved to P8**: `defer key dur|time` (a command; needs the protocol).
- Measured (release, stock kernel): lateness p50 91 ns, **p99 31 µs**, max 442 µs over 10k events; a burst of 100k same-nanosecond entries fires in one pass and is delivered in 31 ms.
- Tests: `tests/repeat.rs` (single / history, coalescing, count, cancel, one-off entries, startup policies, stale items, restart), `tests/scheduler.rs` (on time + repeat, clock jumps with a test clock, startup catch-up after a restart, 100k burst, lateness smoke + ignored 10k report, lost-wakeup stress), router unit test (routing, both overflow modes, unsubscribe on drop).

**Built in P7b (rev 3): retained events, resume, durable subscriptions.**
- **Events are shard state, not rebuilt from the WAL.** WAL frames hold an op's inputs (encoded before it is applied), so rebuilding events would need state replay from an old enough snapshot. Instead each shard's state holds an `EventLog` (`(rev, idx)` → event) that `Fire` appends to; it is in the WAL (by replay) and in snapshots like everything else. Trimming is a state rule: older than `[events] replay_window_secs` or past `replay_max_events`, and behind every durable subscription's ack floor. So **WAL segment retention is unchanged** (no Kafka-style segment holding), and a lagging subscription holds events in memory instead of segments on disk. `OpResult::Fired` now returns the events (the scheduler only routes them).
- Snapshot files are now tagged records (key entry / event / subscription / trim point). No compatibility with older data dirs (pre-release).
- Plain-watch resume: a `Cursor` (last `(rev, idx)` per shard; text `rev.idx,...`) instead of a single `--from-rev`, because revs are per shard. `Db::watch` replays retained events then live ones without duplicates; trimmed history → `Reset { shard }`.
- **Durable subscriptions are per shard**: `SubCreate` / `SubDelete` go to every shard, acks to the event's shard, so all their state is shard-local (no cross-shard coordination). Persisted (ops `SubCreate`, `SubDelete`, `SubAck`, `SubDlq`): config, ack floor, acked set above it, DLQ, replayed DLQ events. In memory: cursor, in-flight table, delivery counts; after a restart unacked events come back with count 1 (counts restart: `max_deliveries` can be exceeded across restarts). `max_inflight` is per shard.
- Pull API on `Db`: `sub_create/sub_delete/subs/sub_info`, `fetch(name, consumer, max)` (due redeliveries, then replayed DLQ events, then new ones; past `max_deliveries` → DLQ), `ack` (durable, `true` exactly once), `nack(delay?)` (backoff list), `claim(min_idle)`, `dlq`, `dlq_apply(Replay|Purge)`. Consumer groups = several consumers on one subscription. No long-poll yet (P8/P9 add waiting on top). `ordered_per_key` blocks the rest of the shard behind a busy key (simplest correct order; `ponytail:` note on the in-flight scan).
- `Deliver::{All, New, From(time)}`; `from(rev)` dropped (revs are per shard).
- Reshard keeps subscription configs, drops event logs, acks and DLQs (ids change).
- **Instead of stateright**: a randomized test (12 rounds of fetch / ack / nack / claim / wait / restart, then drain) checking that every event ends acked exactly once or dead-lettered. A planted bug (ack without the "already done" guard) fails it and two other tests. The crash case is a drop + reopen: an ack is durable before it returns, so SIGKILL adds nothing beyond `tests/crash.rs`.
- **Moved to P8**: `subs list|show|delete` and `subs dlq ...` commands (need the protocol).
- Tests: `tests/subs.rs` (resume + reset, ack / redeliver / DLQ / replay, nack backoff / claim / per-key order, restart redelivery with a zero window, deliver modes and filters, randomized model, snapshot round trip, reshard).

### P8: Binary protocol, Unix socket server, CLI (`kivy-time-proto`, `unix.rs`, `kivy-time-cli`)
**Protocol** (full spec in docs/protocol.md; modelled on the Postgres startup / CancelRequest flow):
- all integers little-endian; `len` counts everything after itself
- frame: `[u32 len][u8 kind][u16 flags][u32 req_id][payload]`
- payload codec: length-prefixed fields with a hand-written codec, shared by WAL and protocol where possible
- handshake:
  - client sends `{min_ver, max_ver, features, token?}`
  - server replies `{ver, features, max_frame, limits, server_version}`
  - a `len` over `max_frame` is rejected before allocating
- many requests in flight per connection
  - `req_id` wraps around: an id still in flight can't be reused
  - streamed responses (`range`, `history`, `watch`, `sub read`) use **credit-based flow control** (`Credit{req_id, n}`) and end with `End`
  - `Cancel{req_id}` stops a stream
- error frame: `{code u16, message, details}`
- versioning: the protocol version is tracked separately from the crate version

**Server:**
- runs in `RuntimeDirectory` with mode 0600 (or 0660 + `[unix] group`)
- peer check via tokio `UnixStream::peer_cred()` against `peer_uids` / gid
- connection limits, idle timeout, graceful drain

**`kivy-time serve`:**
- binds the frontends, starts scheduler and writers
- `sd_notify READY=1` after recovery; `STOPPING=1` and `WATCHDOG=1` (watchdog optional)
- SIGTERM/SIGINT graceful, SIGHUP reload

**CLI flags** (no clashes):
- output: `-o text|json|jsonl`
- time: `--time-format <fmt>`, `--tz`
- value type: `--value <str> | --int | --float | --bool | --value-json '<json>' | --bytes @file`
- connection: `--socket | --http <url>`
- token: `KIVY_TIME_TOKEN` env var or `--token-file` (no `--token`, which leaks into `ps` and shell history)
- `--timeout`
- profiles in `~/.config/kivy-time/cli.toml`; honours `NO_COLOR`

**Commands:**
```
kivy-time serve | health | config … | token create [--scopes …] | completions <shell> | man
kivy-time admin {verify, flush, migrate, reshard, compact, snapshot, backup, restore, export, import, stats, info}
kivy-time set|append|get|history|del|cas|exists|at|range|next|keys|defer|watch|ack|nack|subs …|cron explain|time {now,convert}
```
- `kivy-time health` is used by the Docker `HEALTHCHECK` (exec form, no shell needed)
- `kivy-time time convert` works without a server
- `kivy-time token create` prints `kt_<base62><crc32>` (a GitHub-style format secret scanners can detect) and the sha256 to put in the config
- dynamic key completion through clap `CompleteEnv`
- exit codes follow the error table

**Done when:**
- `tests/e2e/cli.rs` covers every command and exit code
- protocol fuzz targets `frame` and `handshake`
- flow-control and cancel tests
- pipelining bench on one connection ≥ 1M ops/s (`async`)

**Built in P8a (rev 3): protocol, Unix socket server, client, CLI.**
- `kivy-time-proto`: frames as specified. Payloads use the core WAL codec, made public; ops are encoded exactly as in the WAL. The protocol is documented in docs/protocol.md.
- **Only `Watch` is streamed** (credit + `Cancel` + `End`). `range` / `history` / `keys` are paged requests with an `after` cursor, which is simpler and needs no flow control. Durable subscriptions are pulled with `Fetch`.
- The handshake token is accepted but not checked: the Unix socket uses `SO_PEERCRED` (`[unix] peer_uids` / `peer_gid`; empty means the server's own uid and root). Tokens arrive with P9.
- `[unix]` config: `path` (else `$RUNTIME_DIRECTORY`, `$XDG_RUNTIME_DIR/kivy-time`, `<data_dir>`), `mode`, `gid`, `peer_uids`, `peer_gid`, `max_connections` (refused with OVERLOADED), `idle_timeout_secs`, `max_frame_bytes`. A stale socket file is replaced; a live one is an error.
- `kivy-time serve`:
  - sd_notify `READY=1`, `STOPPING=1` and `WATCHDOG=1`, sent straight to `$NOTIFY_SOCKET` (no new dependency)
  - SIGHUP reloads only the log filter
  - shutdown drains connections, then flushes the shards
- `kivy-time-client`: async and pipelined (any number of calls in flight on a clone of `Client`). `Watch` grants credit automatically and sends `Cancel` on drop.
- New `Op::Defer { key, to }` (WAL tag 13): moves the schedule's pending entry, else the latest pending one.
- CLI: `serve`, `health`, `set` (with `--every` / `--schedule` / `--count` / `--until` / `--catch-up` / `--history` / `--max-entries` / `--max-age`), `append`, `get`, `history`, `del`, `cas --rev`, `exists`, `at`, `range`, `next`, `keys`, `defer`, `watch` (`--from` cursor, `--count`), `ack`, `nack`, `subs {create, delete, list, info, fetch, claim, dlq [--replay|--purge]}`.
  - Flags: `-o text|json|jsonl`, `--time-format`, `--tz`, `--socket` / `$KIVY_TIME_SOCKET`, `--token-file` / `$KIVY_TIME_TOKEN`, `--timeout`.
  - Exit codes follow the error table.
  - `--http` is left for P9.
- Instead of the `frame` / `handshake` fuzz targets (cargo-fuzz is not installed): a proptest that decoding arbitrary bytes never panics, plus round-trip tests for every message. Real fuzz targets → P16.
- **Bench: 274k ops/s with one op per request, 2.2M ops/s with 64 ops per request**, on one connection. The 1M target holds only with batching; merging consecutive `Write` frames on the server → P16 (see benchmarks.md).
- Tests:
  - `kivy-time-proto` unit tests
  - `kivy-time-client/tests/client.rs`: requests and error codes, 2000 calls pipelined at once, watch, exact credit accounting, req_id reuse, Cancel/End, oversized frame, missing Hello, connection limit, graceful drain
  - `kivy-time-cli/tests/e2e/cli.rs`: every data command and exit codes 0/2/3/4/5/6. Exit 7 (timeout) is untested.
- Mutation check: a server that doesn't consume credit fails the flow-control test.

**Built in P8b (rev 3): tokens, completion, man, profiles, online admin.**
- `kivy-time token create [--name] [--scopes read,write,admin[:prefix]]` prints the token and an `[[auth.tokens]]` snippet holding its sha256. The format code lives in `kivy-time-server/src/tokens.rs` (`generate`, `well_formed`, `hash`, `check_scope`) so that P9 can reuse it.
  - The checksum is **crc32c** (already a dependency) instead of crc32.
  - New dependency: `sha2`.
- `kivy-time completions <shell>` prints the `clap_complete::CompleteEnv` registration script (it re-runs itself with `COMPLETE=<shell>`). Key arguments complete dynamically from the running server: the default socket and profile, a 1 s limit, 200 keys at most.
- `kivy-time man` prints kivy-time(1); `kivy-time man --dir D` writes one page per command (`clap_mangen`).
- Profiles in `cli.toml` (`--profile` / `$KIVY_TIME_PROFILE`, else `default`). Order: command-line flag, then profile, then default. The CLI never prints colour, so `NO_COLOR` holds trivially.
- `admin flush` (`Db::flush`: waits on `on_durable` for each shard's current rev) and `admin snapshot` (`Db::snapshot`: a per-shard request lane taken by the writer after its batch, which calls `snapshot_now`) as protocol kinds 23 and 24. `admin stats` and `admin info` use `Stats` plus the handshake's `Welcome`.
- **Not separate commands:** `compact` (for the memory engine a snapshot already compacts; fjall compaction comes with P12). `backup`, `restore`, `export`, `import` and `migrate` stay in P13.
- `kivy-time man | head` and similar exit quietly on a broken pipe.
- New doc: docs/cli.md. The e2e test covers online admin, tokens, completion (script and server-backed key completion), man and profile precedence.

### P9: HTTP API (`http/`)
**Server setup:**
- axum 0.8.9 served through a **hyper-util builder**: HTTP/1 header read timeout, max header size, HTTP/2 max concurrent streams, keep-alive
- TLS through axum-server / rustls

**Routes** (all `/v1`; keys percent-encoded, so `/` becomes `%2F`; one parameter per path segment):
- keys:
  - `PUT|GET|HEAD|DELETE /keys/{key}` (ETag = `mod_rev`; `If-Match` → CAS, 412 on mismatch; `If-None-Match: *` = create-only)
  - `POST /keys/{key}/defer`
- history entries:
  - `POST /keys/{key}/entries`
  - `GET /keys/{key}/entries?from&to&limit&reverse&cursor`
  - `DELETE /keys/{key}/entries/{entry_id}` (`entry_id = <time_ns>:<seq>`, parsed in the handler)
- queries: `GET /at?t=`, `GET /range?from&to&limit&cursor`, `GET /next?n=`, `GET /keys?prefix&after&limit` (opaque `next_cursor` plus an RFC 8288 `Link` header)
- `POST /txn`, `POST /batch`; both accept an `Idempotency-Key` header (IETF draft): key + request hash stored per token with a TTL; a replay returns the stored response, and the same key with a different body → 422
- events:
  - `GET /watch?filter=` (SSE)
  - `GET /ws` (WebSocket)
  - `POST /tickets` → a short-lived single-use ticket for browser `EventSource` / `WebSocket`, which can't send headers (`?ticket=`, removed from logs)
- subscriptions:
  - `POST|GET /subs`, `GET|DELETE /subs/{name}`
  - `GET /subs/{name}/events` (SSE)
  - `POST /subs/{name}/read`, `POST /subs/{name}/ack`, `POST /subs/{name}/nack`, `POST /subs/{name}/claim`, `GET /subs/{name}/dlq`
- `GET /time/convert?t=&format=`
- admin: `POST /admin/{reload,flush,snapshot,compact,backup}`, `GET /admin/{stats,info,config}`
- unauthenticated: `GET /health`, `/livez`, `/ready`, `/readyz`, `GET /metrics` (can be protected)
- query options `time_format`, `tz`, `durability` on the relevant routes; errors in RFC 9457 format

**SSE:**
- keep-alive comment every 15s, `retry:` field, `id:` = event id
- resume with `Last-Event-ID` inside the replay window, otherwise `event: reset`
- headers `Cache-Control: no-cache`, `X-Accel-Buffering: no`
- docs recommend HTTP/2 for browsers, because browsers allow about 6 HTTP/1.1 connections per origin

**WebSocket:**
- `Origin` check against `allowed_origins`, ping every 30s
- max message size set to our limits (tungstenite's default is 64MiB)
- bounded send queue, disconnect on overflow

**Layers:**
- request-id, trace (with `traceparent`), compression (event streams are skipped by default), CORS, body limit, per-token rate limit
- timeout + concurrency limit on **request/response routes only**; streaming routes get their own connection cap

**Auth:**
- Bearer token; tokens stored as sha256, compared in constant time
- scopes `read/write/admin` plus optional key-prefix scopes (object-level authorization, OWASP API1)
- localhost bind by default

**OpenAPI:** **generated with utoipa + utoipa-axum** (`OpenApiRouter`, so routes and spec come from the same code), committed as `docs/openapi.json`. CI fails if it's out of date, and runs spectral lint.

**Done when:**
- integration tests for every route and error code
- keys containing `/ : % {}` work
- tests for ETag/If-Match, Idempotency-Key replay, SSE resume + reset + keep-alive, WebSocket origin/ping/overflow, browser ticket flow
- slowloris test (header timeout)
- auth/scope/rate-limit tests; OpenAPI diff check

**Built in P9a (rev 3): HTTP API core.**
- `kivy-time-server/src/http/`: axum 0.8.9, served through the hyper-util `auto::Builder` (HTTP/1 header read timeout, max header size via `max_buf_size`, HTTP/2 max streams, graceful shutdown via `GracefulShutdown`). It starts with `kivy-time serve` when `[http] listen` is set (default `127.0.0.1:7170`). Every route in the plan is built except `/ws` and `/tickets` (P9b) and `admin/backup` (P13). The full reference is docs/http.md.
- Config `[http]` (limits, timeouts, SSE, idempotency TTL, `metrics_public`) and `[auth] tokens`. **A non-loopback listen without tokens is a config error.** Tokens reload on SIGHUP and on `POST /admin/reload` (which sends SIGHUP to the server itself).
- Auth:
  - The hash of the presented token is compared in constant time against every entry.
  - Scopes with prefixes; `admin` includes the others.
  - Listings are filtered to readable keys, and watch/subscription filters must lie inside the token's scope.
  - Token-bucket rate limit per token.
- Middleware written in-house instead of tower-http (no new dependencies): request id (a client `X-Request-Id` is kept, and it appears in problems through a task-local) plus the access log (path only); concurrency limit and timeout on request/response routes only; the streaming cap as a semaphore. Errors are RFC 9457, including axum's own rejections (body too large → 413, wrong content type → 415, bad JSON → 400, wrong shape → 422, and the 404/405 fallbacks).
- `Idempotency-Key` on txn/batch: per token, request hash, TTL; replay, 422 on a different body, 409 while in progress. **In memory** (`ponytail:` note).
- **Watch filters**: `key`, `prefix*`, `*`. Full glob filters are still not done; they need a core `Filter::Glob`.
- SSE: `retry:`, keep-alive comments, `id:` = cursor (watch) or event id (subscription), `Last-Event-ID` resume, `event: reset`, `X-Accel-Buffering: no`. Streams end on shutdown. Subscription SSE and `read` long-polls poll `fetch` with backoff (`ponytail:` note; a notify would cut latency).
- Shared code: `kivy-time-server/src/json.rs` (value, entry, event and key JSON, now also used by `kivy-time -o json`) and `input.rs` (durations, modes, catch-up, write→op, also used by `kivy-time set`). New dependencies: axum, hyper, hyper-util, futures-util. sha2 was added in P8b.
- Tests (`kivy-time-server/tests/http.rs`, raw HTTP/1.1, no client dependency):
  - every route; keys containing `/ : % { }` and spaces; ETag, If-Match and If-None-Match; HEAD; paging with Link
  - txn and batch; Idempotency-Key replay and mismatch
  - every 4xx problem; request id
  - auth: 401 (both kinds), 403, prefix filtering, 429 with Retry-After; refusing a non-loopback listen without tokens
  - SSE: keep-alive, retry, resume, reset; stream cap 503; subscription long poll, nack, ack, SSE
  - slowloris cut-off; concurrency limit 503 and the long-poll cap
- Mutation check: ignoring prefix scopes fails the auth test.
- **P9b (next)**: WebSocket (`/ws`: Origin check, ping, max message size, bounded queue), `/tickets` for browsers (query string dropped from logs), TLS (axum-server/rustls), utoipa + `docs/openapi.json` with a diff check, CORS, compression, `traceparent`.

**Built in P9b (rev 3): WebSocket, browsers, TLS, OpenAPI.**
- `/v1/ws` (axum ws):
  - The same watch as SSE, as JSON messages.
  - `Origin` checked against `[http] allowed_origins`; ping every `ws_ping_secs`; `max_message_size` / `max_frame_size` = `ws_max_message_bytes`.
  - The bounded queue is the subscription's (`subscriber_queue`): overflow sends `lagged`, then closes with 1013. Shutdown closes with 1001.
  - Counts against `max_streams`.
- `POST /v1/tickets`: single-use (removed when redeemed), carries the token's scopes, `ticket_ttl_secs`. Accepted only as `?ticket=` on GET stream routes and only without an `Authorization` header. The access log already records only the path.
- TLS:
  - tokio-rustls with **aws-lc-rs**: the ring provider is deprecated in rustls 0.23 because it has no post-quantum key exchange.
  - PEM via rustls-pki-types; ALPN `h2`, `http/1.1`.
  - The handshake runs in the connection task with the header-read timeout, and the graceful `watcher()` covers the connection after it.
  - The certificate is swapped on SIGHUP (bad files keep the old one). Turning TLS on or off needs a restart.
  - Chose this instead of axum-server so the hyper-util builder (limits, graceful) stays.
- CORS and gzip via tower-http 0.7 (both off for event streams by tower-http's own predicate; CORS only when `allowed_origins` is set).
- `traceparent`: the trace id is validated and recorded in the request span and the access log. Not exported anywhere; an OTLP exporter comes with P14 if wanted.
- OpenAPI:
  - The routers are utoipa-axum `OpenApiRouter`s, so routes and spec come from the same `#[utoipa::path]` annotations.
  - `finish()` adds the bearer scheme, global security, and a `default` problem+json response.
  - Served at `/v1/openapi.json` and checked in as `docs/openapi.json`. The test `openapi_is_current` fails on drift and also checks that every `$ref` resolves.
  - Aliases (`/livez`, `/readyz`, `/admin/compact`) stay undocumented plain routes.
  - **No spectral lint** (needs Node). Add it to CI if the spec gets external consumers.
- Response bodies are documented as free-form JSON (`serde_json::Value`); request bodies and parameters have real schemas. Typed response structs can come when an SDK is generated from the spec.
- Tests:
  - tickets: single use, stream-only, scope
  - CORS preflight, allow and deny; gzip on, and never on SSE
  - WebSocket: Origin 403, ping, due, lagged + 1013
  - HTTPS with an rcgen certificate; plain HTTP on the TLS port fails; bad key file is an error
  - traceparent parsing; OpenAPI drift
- Mutation check: skipping the Origin check fails the WebSocket test.

### P10: Webhooks and hook commands (`webhooks/`, `hooks.rs`)
**Webhooks** follow the **Standard Webhooks** spec:
- each webhook is a durable subscription delivered by HTTP POST (so it gets the retained log, `durable_rev` gating and the DLQ)
- headers: `webhook-id` (= event id), `webhook-timestamp`, `webhook-signature: v1,<base64 HMAC-SHA256(secret, id.ts.body)>`
- secrets `whsec_…`; several signatures are sent during secret rotation; docs say receivers should allow ±5 minutes on timestamps
- receiver examples use the official `standardwebhooks` Python and Node packages
- `traceparent` header included

**SSRF protection** (`ssrf.rs`):
- resolve the hostname with a custom `reqwest` DNS resolver
- **reject** loopback, RFC1918, link-local 169.254/16, CGNAT 100.64/10, 0.0.0.0/8, multicast, `::1`, `fc00::/7`, `fe80::/10`, and IPv4-mapped IPv6
- connect to the IP that was checked (so DNS rebinding can't switch it)
- redirects off; response body capped; connect and total timeouts
- `allow_private`, `allow_hosts`, `https_only` settings

**Retries:**
- Svix schedule: immediately, then 5s, 5m, 30m, 2h, 5h, 10h, 10h (configurable), with jitter
- honour `Retry-After`; `410 Gone` disables the endpoint; per-host concurrency limit
- after the last retry → DLQ + metric + `error` log

**Hooks:**
- `[[hooks]] filter, command=[argv], timeout, max_concurrency`
- event JSON on stdin, `KIVY_TIME_*` env vars, no shell
- documented that `MemoryDenyWriteExecute` in the systemd unit breaks hooks that use a JIT runtime (node etc.) unless it is turned off

**Done when:**
- a signature test that passes with the official library
- the SSRF test matrix (private IPs, rebinding DNS, redirects, IPv6 mapped)
- retry / Retry-After / 410 / DLQ tests
- hook timeout and concurrency tests

**Built in P10 (rev 3): webhooks and hooks.**
- `kivy-time-server/src/webhooks/{mod,sign,ssrf}.rs` and `hooks.rs`.
- **One delivery loop** (`webhooks::deliver`) for both. Each target is a durable subscription (`webhook/<name>`, `hook/<name>`, `Deliver::New`). The loop fetches up to its free concurrency slots and runs the send. Then:
  - ok → ack
  - retry → `nack` with the next schedule step (±20% jitter) or `Retry-After` (capped at 1 day)
  - after the last attempt → `nack(0)`; the core's `max_deliveries` moves the event to the DLQ on the next fetch, with an `error` log and `kivy_time_deliveries_total{outcome="dead"}`
  - 410 → the endpoint stops until restart (`ponytail:` note: its subscription keeps holding retained events)
- The loop polls `fetch` with 2 → 200 ms backoff, like the HTTP long poll.
- **Subscriptions are reconciled at start:** missing ones are created; `webhook/*` and `hook/*` subscriptions no longer configured are deleted; changed ones are recreated (they start over from new events). A test checks that a restart with the same config keeps pending events.
- **Config:** `[webhooks]` plus `[[webhooks.endpoints]]` and `[[hooks]]`; restart only, no reload. Secrets are hidden in `to_toml` (`config show`, `/v1/admin/config`). Endpoints and hooks are configured only in the config file; registering them through the HTTP API can come later if needed.
- **Signing:** hmac 0.13 + sha2 0.11 + base64 0.23. One signature per secret (rotation). The body is `{type: "kivy-time.due", timestamp, data: event}`.
  - Checked against the Svix/Standard Webhooks test vector in a unit test.
  - In the integration test, checked by the **official `standardwebhooks` Python package**, for both secrets, when `STANDARDWEBHOOKS_PYTHON` points at a Python that has it (otherwise skipped with a note). CI should install it.
- **SSRF** (reqwest 0.13, rustls via aws-lc-rs like the server):
  - A custom `Resolve` checks every answer and refuses the host if any address is blocked. reqwest connects to exactly those addresses.
  - IP literals (which reqwest doesn't resolve) are checked at start and on every send.
  - Blocked ranges: the plan's list plus 192.0.0/24, 198.18/15, 240/4, documentation ranges, IPv4-compatible, NAT64 and 6to4 with a blocked v4.
  - `no_proxy()`; `redirect::Policy::none()`; connect and total timeouts; response body read up to a cap; per-host semaphores.
- **Hooks:** tokio process, no shell, own process group, `kill_on_drop`. A timeout kills the whole group. Attempts wait 1s, 5s, 30s, then 5m.
- Metric `kivy_time_deliveries_total{kind,target,outcome}`.
- New dependencies: reqwest, hmac, base64; tokio `process`. rcgen and tokio-tungstenite are dev-only from P9b.
- Docs: docs/webhooks.md (receivers with the official Python and Node packages, retries, SSRF, hooks, `MemoryDenyWriteExecute`), docs/config.md.
- Tests (`tests/webhooks.rs`, local axum receiver):
  - signatures; filter; headers; traceparent
  - retry schedule timing; Retry-After; same `webhook-id` on retries; DLQ after the last attempt; 410 stops the endpoint; clean stop
  - SSRF: IP literals including `::ffff:127.0.0.1`, `::1` and metadata; a name resolving to loopback; `allow_hosts`; redirect not followed; `https_only`
  - unit tests: the full blocked/allowed matrix and a rebinding resolver
  - hooks: concurrency cap reached but not exceeded; stdin and env; timeout kills the group and children, retry, then DLQ; reconcile removes dropped hooks
- Mutation checks:
  - dropping the `.` after the timestamp in the signed content fails the official verification
  - skipping the resolver check fails the SSRF test

### P11: RESP (Redis protocol) frontend (`resp/`)
**Parser and transport:**
- own parser with **limits enforced before allocating** (see Limits); fuzzed
- `redis-protocol` 6.0 is stale, so it isn't used
- RESP2 + RESP3 (`HELLO 3`, push frames); no attribute type
- pipelining
- TLS on `[resp]`
- cross-protocol guard: close the connection on lines starting with `POST` or `Host:`
- per-client output buffer limit for subscribers; disconnect when exceeded

**Connection and compatibility commands:**
- `HELLO [ver] [AUTH u p] [SETNAME n]` (reply map: server, version, proto, id, mode=standalone, role=master, modules=[])
- `AUTH`, `CLIENT SETINFO|SETNAME|GETNAME|ID|INFO`, `RESET`, `SELECT 0`, `QUIT`, `PING`, `ECHO`
- `INFO` (includes `redis_version`, `loading:0`, server/clients/memory/persistence sections)
- `COMMAND COUNT|DOCS|INFO`, `CONFIG GET` (empty replies), `DBSIZE`, `TIME`
- `-NOAUTH` when credentials are missing, `-WRONGPASS` when they are bad

**Native commands** (`KT.` prefix, following the module convention `JSON.`, `TS.`):
- `KT.SET`, `KT.APPEND`, `KT.GET`, `KT.HISTORY`, `KT.DEL`, `KT.CAS`, `KT.AT`, `KT.RANGE`, `KT.NEXT`, `KT.KEYS`, `KT.DEFER`, `KT.CONVERT`
- durable subscriptions, Redis Streams style: `KT.SUB.CREATE`, `KT.SUB.READ name [CONSUMER c] COUNT n BLOCK ms`, `KT.ACK`, `KT.NACK`, `KT.CLAIM`, `KT.SUB.DLQ`

**Aliases:**
- `EXISTS DEL GET SET KEYS SCAN TYPE` (value = time)
- `ZADD ZRANGEBYSCORE ZRANGE…BYSCORE ZREM ZCARD ZSCORE` on the virtual sets `kt:due` / `kt:time`, with string scores in nanoseconds

**Pub/sub** (plain watch only): `SUBSCRIBE` / `PSUBSCRIBE kt:due:<key>`, `kt:changes:<key>`. Under RESP2 a subscribed connection can only send (P)(UN)SUBSCRIBE / PING / QUIT / RESET, as in Redis.

**Docs:** docs/resp.md with a compatibility table.

**Done when:**
- `redis-cli` (including `COMMAND DOCS`)
- `redis-benchmark -P 16` (target ≥ 1M ops/s for pipelined `KT.SET`)
- connection tests with redis-py, ioredis, go-redis v9 (`HELLO` + `SETINFO`), Jedis and redis-rs, run in CI containers
- fuzz target `resp`

**Built in P11 (rev 3): RESP frontend.**
- `kivy-time-server/src/resp/{mod,parser,cmds,pubsub}.rs` (the planned `compat` lives in `cmds`).
- **Parser:** own parser. Multibulk and inline; limits (bulk = `value_max_bytes` + 1 KiB, `multibulk_max`, `inline_max_bytes`, `query_buffer_max_bytes`) are checked before allocating. Protocol errors reply `-ERR Protocol error` and close.
- **Encoder:** RESP2 and RESP3 (maps, `_`, `#`, `,`, `>` pushes; no attribute type). JSON → RESP for structured replies.
- **The fuzz target is a proptest** (never panics, never over-consumes, round-trips) because cargo-fuzz isn't installed. A `fuzz/resp` target comes with the fuzz workspace (P15).
- **Design: routed through HTTP.**
  - Most `KT.*` commands become an in-process request to the axum router (`tower_service::Service::call`) with the connection's token. They get exactly the HTTP behaviour (parsing, scopes, errors, rate limits) with no duplicated logic.
  - The `ROUTED` table maps positionals and options to path, query and body.
  - Exceptions: `KT.CAS` (If-Match / If-None-Match), `KT.SUB.DLQ` actions, and the batched writes.
- **Pipelining:**
  - All complete commands in the buffer run in order, with replies in order.
  - A run of `KT.SET` / `KT.APPEND` / `SET` (same durability, up to `batch_max`) becomes **one `Db::submit`** using `App::write_op`, so `GET` after `SET` in a pipeline sees the write.
  - Benchmark (in-process client, 16 cores): **0.77M ops/s at -P16 × 32 connections, 1.04M at -P64**. The 1M target at -P16 is not met yet; the cost is per batch, so merging batches across connections (P16) is the fix. `redis-benchmark` isn't installed.
- **Auth:**
  - `AUTH [user] token` and `HELLO … AUTH`; `-NOAUTH`, `-WRONGPASS`, `-NOPERM`. `RESET` logs out.
  - The version switch in `HELLO` applies only after a successful login (a bug the test found).
  - Aliases and batched writes use the scopes from login time and skip per-command rate limits; routed commands re-check per call. Documented.
  - A non-loopback `resp.listen` needs tokens.
- **Compatibility:** `HELLO`, `CLIENT SETINFO|SETNAME|GETNAME|ID|INFO`, `SELECT 0`, `INFO` (`redis_version:7.4.0`, `loading:0`), `COMMAND [COUNT|LIST|INFO|DOCS]` (DOCS empty), `CONFIG GET` (empty), `DBSIZE`, `TIME`, Redis-style unknown-command errors.
- **Aliases:** value = time.
  - `SET key time`, `GET`, `DEL`, `EXISTS`, `TYPE`, `KEYS` / `SCAN` (glob with the literal-prefix range; the cursor is the hex of the last key).
  - `ZADD [NX|XX] [CH]`, `ZRANGEBYSCORE`, `ZRANGE … BYSCORE`, `ZSCORE`, `ZREM`, `ZCARD` on `kt:due` = `kt:time` (one set: keys by latest-entry time, string ns scores).
  - **Simplified:** `kt:due` isn't limited to pending entries; GT/LT/INCR and rank ranges are refused.
- **Pub/sub:**
  - `SUBSCRIBE kt:due:<key>`, `PSUBSCRIBE kt:due:<prefix>*` (trailing `*` only). One plain watch per subscription (`Overflow::Disconnect`); falling behind `subscriber_queue` disconnects the client (the output buffer limit).
  - The RESP2 subscribed-mode restriction; RESP3 pushes.
  - **`kt:changes:<key>` is not built**: the core has no write-change stream. Add it if a client needs change notifications.
- **TLS:** `[resp] tls_cert/tls_key` via `http::tls::files` (restart to change). Cross-protocol guard on `POST` / `Host:`. `max_connections` gets `-ERR max number of clients reached`.
- **Tests** (`tests/resp.rs`):
  - raw bytes: handshake and compat commands; cross-protocol; protocol error
  - auth and scopes; native commands over redis-rs 1.8 in RESP2 and RESP3; aliases; durable subscriptions
  - pub/sub: RESP2 restrictions, RESP3 push, slow-subscriber disconnect
  - pipelining order with interleaved reads and errors; TLS
  - **redis-py 8.2** (both protocols, SETINFO, pub/sub) when `REDIS_PY_PYTHON` is set
  - the benchmark is `#[ignore]`
- **Client checks not done here:** ioredis, go-redis, Jedis and `redis-cli` aren't installed; they belong in the CI client matrix (P15).
- Mutation check: dropping the scope check from batched writes fails the auth test.

### P12: Storage extensions (`engine/fjall.rs`, `vlog.rs`, `wal/io_uring.rs`)
**FjallEngine** (fjall 3, feature `fjall`):
- one `Database`, with `Keyspace`s `keys`, `by_time`, `due`, `entries`, `meta`
- durability mapping:
  - `async` → `PersistMode::Buffer`
  - `group` / `sync` → `persist(SyncData)` from a single committer per batch
  - `SyncAll` only when metadata changed
- large values use **fjall's built-in KV separation** (`KvSeparationOptions`), not our vlog
- an in-memory cache of the `due` head for the scheduler
- event retention / `events_since` comes from a `events` keyspace with TTL compaction
- the generic engine test suite (P3–P7 tests) runs unchanged

**Value log** (memory engine only):
- large values are written **inside the WAL** (one fsync covers them)
- at snapshot time, they are moved into `vlog` segments and the snapshot stores pointers `(seg, off, len, crc32c)`
- reads use `pread` with an LRU cache
- GC rewrites segments whose live ratio is < 50%, through a writer op that updates the pointers (crash-safe), and honours retained snapshots and backups

**io_uring WAL writer** (feature `io-uring`):
- registered buffers, linked write + fdatasync
- **runtime fallback** to std I/O on `EPERM` / `ENOSYS`, with a `warn`. This covers `kernel.io_uring_disabled`, Docker's default seccomp profile and systemd `SystemCallFilter`.
- std stays the default unless benchmarks show a clear win

**Done when:**
- the engine suite passes on memory, memory+vlog and fjall
- LazyFS + failpoint crash tests for each
- std vs io_uring benches recorded, and the default decided from them

**Built in P12a (rev 3): engine split + FjallEngine.**
- **No `Engine` trait.** The write path is generic instead:
  - `engine::State<K, I>` with `KeyTable` (keys plus ids/order) and `IdxTable` (`by_time`/`due`); `Snapshot = State<MemKeys, TimeIdx>`.
  - All semantics (`put`, `fire`, `defer`, retention, sweep, txn) are written once and monomorphized.
  - Reads go through `ShardView` / `ShardReader` (enum Mem | Fjall), and the shard writer through `enum Backend`.
  - `View::get` now returns `Arc<KeyEntry>`.
- **fjall 3.1** (always built, not a cargo feature):
  - one `Database` at `<data_dir>/fjall`, with per-shard keyspaces `s<i>_keys|ids|time|due|events|subs|meta`;
  - `MANIFEST.engine` is enforced (`DataDir::open_engine`).
  - **Write overlay:** keys are loaded on first touch into imbl maps, so txn backup stays O(1); index changes are collapsed to their final state per cursor; one atomic `WriteBatch` per batch, rolled back on failure (failpoint `fjall-commit`).
  - **Durability:**
    - `async` = commit (`PersistMode::Buffer`);
    - `group`/`sync` wait for `wal::ExternalSync`, the WAL flusher generalized to call `persist(SyncData)`;
    - journals capped at 64 MiB, because startup replays them.
  - **KV separation:** fjall's own, on `keys` and `events`.
  - **Due head:** an in-memory lower bound (`floor`) that due scans seek from. Without it, tombstones at the head made every batch rescan them: 39k ops/s, now 257k vs 417k for memory (docs/benchmarks.md).
  - **Events and subscription state:** kept in memory (bounded) and written through as diffs: new or trimmed event positions, changed sub `Arc`s. Not an `events` keyspace with TTL compaction.
- **Deviations / ceilings:**
  - a history key is one record (no `entries` keyspace), so each write rewrites the whole history;
  - sweep scans every key;
  - read errors in views are logged and read as missing;
  - reshard and verify are memory-only;
  - `admin snapshot` = `persist(SyncAll)`.
- **Tests:**
  - `tests/fjall.rs` differential proptest: random ops (txns, fire, defer, repeat, sweep, subscriptions, reopen) applied to memory and fjall with the same `now`, then every read compared (rev, stats, keys, get, history, paged range, next_due, due, events, subs). 3000 cases pass.
  - Mutations caught: subscriptions not persisted, trimmed events not removed, pending count off, floor not lowered.
  - `KIVY_TIME_TEST_ENGINE=fjall` runs the db, subs, scheduler and CLI e2e suites on fjall (all pass).
  - SIGKILL crash test in `fjall-group` and `fjall-async` modes. The child now signals ready, so kills land during writes.
- **Not done in P12a:** LazyFS (not installed), the value log (P12b), io_uring (P12c).

**Built in P12b (rev 3): value log** (`kivy-time-core/src/vlog.rs`).
- **`Value::Ref(Arc<VRef>)`:** the pointer carries its shard's `Arc<Vlog>`, so `.resolved()` works anywhere.
  - Reads resolve it: memory `ShardView` get/history/range/next_due, `fire` (events get the value; the entry keeps the pointer), txn `Check::Value` (`PartialEq` resolves mixed pairs), reshard (inlines).
  - The server's JSON mapping has a fallback arm.
  - Codec tag 7 = pointer; `Dec::with_vlog` is needed to decode it (snapshot files only; WAL frames and the wire never carry pointers).
- **Moves at snapshot time (WiscKey-style):**
  - The job relocates on its own copy: inline entry values ≥ `vlog_threshold`, plus the live values of segments < 50% live (GC), all go into one new fsynced segment per job.
  - It writes `snap/<rev>.segs` (only when non-empty), then the snapshot.
  - The writer then **swaps** entries that still hold the moved representation (Arc identity, or the same `Loc`). No rev, no WAL record: a representation change.
- **No GC writer op**, unlike the plan: the swap is unlogged, and recovery (snapshot pointers + WAL inline values) gives the same content.
- **Deletion:** a segment is deleted when it is older than the job's cutoff and in no kept snapshot's `.segs`. Refs created after a snapshot's clone are copies of refs it already has, or point at newer segments.
- **Cache:** LRU via `quick_cache` (64 MiB per shard, weighted by length).
- **Defaults:** core default threshold `usize::MAX` (off); the server passes `storage.vlog_threshold_bytes` (4096).
- **Read failures** (I/O or crc) panic the reader, or the writer when firing. Like failed fsyncs, never served as wrong data.
- **Tests:**
  - `tests/vlog.rs`: move + reopen + WAL inline; fire + txn compare against a pointer; GC copy-forward + deletion after retention + verify.
  - Mutations caught: deleting referenced segments, no GC copy, no swap.
  - Crash test `vlog-group` / `vlog-async` modes (half the sets are 300-byte strings, threshold 64): every acknowledged write and an exact prefix. Segments stay bounded (2–3) under constant rewrites.
- **Ceilings:**
  - `get` on a history key resolves every moved entry;
  - each job makes a new segment (no appending);
  - backups will need to pin `.segs` (P13).

**Built in P12c (rev 3): io_uring WAL I/O** (`kivy-time-core/src/uring.rs`, feature `io-uring`, config `storage.io_uring`).
- **Scope:** the WAL's `pwrite` and `fdatasync` go through a per-thread ring (writer and flusher each have one).
- **Fallback:** on any setup failure (EPERM/ENOSYS: sysctl, Docker seccomp, systemd `SystemCallFilter`), or ENOSYS/EINVAL from an op, it warns once and uses std I/O for the rest of the process. Covered by failpoint `uring-setup` in `tests/uring.rs`.
- **Unsafe:** limited to that module (`#![allow(unsafe_code)]`, one `push` with a SAFETY note).
- **Not done:** registered buffers and linked write+fdatasync. Writes and syncs are on different threads and each op waits for its completion, so neither would save anything.
- **Benchmark** (SATA SSD, btrfs, docs/benchmarks.md): group 31k ops/s for both; async 0.95–0.99M for std vs 0.93–0.96M for io_uring. **No win, so std stays the default build and `io_uring = false`.**
- **Tests and CI:**
  - crash test `uring-group` mode (feature-gated) passes;
  - CI clippy-checks the feature and runs the uring and crash tests with it;
  - CI also runs the db, subs, scheduler and CLI e2e suites with `KIVY_TIME_TEST_ENGINE=fjall`.
- **Still open from P12's done-when:** LazyFS power-loss tests for each engine. LazyFS is not installed; same gap as P4.

### P13: Backup, restore, export/import, migration (`backup.rs`, `admin.rs`)
**Backup:**
- `kivy-time admin backup <dir>` runs while the server is live (also via HTTP)
- a **barrier**: every shard writer pauses, appends a `BackupBarrier` op, and acknowledges; all are released together (a few µs). This gives a consistent cut across shards.
- copies snapshot + WAL up to the barrier, plus pinned vlog files and MANIFEST, then writes a checksum list

**Restore:**
- `kivy-time admin restore <dir> --data-dir X` restores into a staging dir, verifies, then fsync + renames into place

**Export / import:**
- export: JSONL (whole key state), filtered by prefix / range, streamed
- import: JSONL or CSV (`key,time[,value]`), batched

**Migration:**
- `kivy-time admin migrate` requires a fresh backup (or `--backup-to`), writes into a new directory, then swaps it in
- feature flags + `last_writer_version` stop downgrades
- a fixture directory for each format version is kept in `tests/fixtures/`

**Maintenance:**
- `compact` (snapshot + WAL trim + vlog GC)
- `info` / `stats` (per shard: keys, entries, bytes, rev, durable_rev, flush lag, sub lag; memory; scheduler queue depth)

**Done when:**
- a backup taken under load restores to the exact barrier state
- export → import round-trip is identical
- migration of v1 fixtures; a downgrade attempt is refused

**Built in P13a (rev 3): backup and restore** (`kivy-time-core/src/backup.rs`, `Db::cut`, `Db::backup`).
- **Barrier:** `Db::cut` queues a `Ctl::Cut` on every shard's control lane (the snapshot lane, generalized). Each writer, after its current batch, replies with its O(1) view and waits at a `std::sync::Barrier` until all shards have one.
  - Consistent: a write acknowledged before another began is in any cut that holds the second.
  - Nudges use `try_send` (no await), so a dropped caller can't leave the barrier half-armed.
  - No `BackupBarrier` WAL op: the views are the cut.
- **Backup = fresh snapshots, not copied snapshot+WAL:** `DIR/shard-<i>/snap/<rev>.snap` with values inlined (`Snapshot::inlined`; nothing to pin in the value log), then `BACKUP.json` last: format, version, engine, shards, revs, content checksum (reshard's digest), per-file size + xxh3.
  - fjall shards are dumped with `FjallView::to_snapshot` (in RAM: ponytail note).
  - Absolute paths only; the directory must not exist (400 / `INVALID_ARGUMENT`).
- **Restore** (offline, `kivy-time admin restore DIR --data-dir X [--engine]`):
  - checks the files and refuses a newer format;
  - builds `X.restore-tmp` with either engine (fjall via `FjallStore::ingest`: one commit of the whole snapshot), so it also converts between engines;
  - reopens it, compares the content checksum, then renames.
- **Surfaces:** proto `Backup { dir }` (kind 25) → `Revs`; `POST /v1/admin/backup` → `BACKUP.json`; `kivy-time admin backup DIR` (online), `kivy-time admin restore` (offline).
- **Tests:**
  - backup under load (a causal chain + noise, value-log values) → restore into both engines: exact revs, key count, the chain is a prefix, inlined values, writable;
  - 300 cuts under load over 16 shards, each checked for chain gaps (a missing barrier fails about 3 runs in 5);
  - damaged file, newer format, relative path, existing directory refused;
  - CLI e2e backup → restore → serve; HTTP scope + 400.
- **Fixed:** a race in `subs.rs` `watch_resume_and_reset` (read before routing; it failed under load).

**Built in P13b (rev 3): export/import, format fixtures, per-shard stats.**
- **`Op::Load { key, ke }`:** replaces a whole key with a given state.
  - Validated: mode matches entries, seqs below `next_seq`, the schedule's `next` is a pending entry, key/value limits.
  - The shard sets its own id and revs (`version` + 1 over an existing key); the old key's index entries are replaced.
  - WAL tag 14; the protocol carries it through the shared op codec. Allowed in txns.
- **JSONL** (`kivy_time_server::json::{export_line, import_line}`): key, mode, `next_seq`, created/updated, entries `{time ns, seq, state, type, value}`, readable `sched`. Ids/revs left out.
- **CLI:**
  - `kivy-time admin export [--prefix] [--from] [--to]`: online, paged keys + `get` per key. Not a cut, by design (backup is the cut). Range filters select keys and export them whole.
  - `kivy-time admin import FILE|- [--format jsonl|csv] [--batch]`: `Load` per JSONL line; CSV `key,time[,value]` → `Set` (no quoting: ponytail note). Errors name the line.
- **Tests:**
  - e2e: export → import → export is byte-identical (single, history, bytes, JSON, float, a fired entry, a schedule);
  - prefix filter; CSV with commas in the value; a bad CSV line names its line;
  - core `Load` test on both engines: validation, index swap, WAL replay.
- **Migration:**
  - `tests/fixtures/v1/` (snapshot + value-log segment + `.segs` + WAL to replay; regenerate with the ignored `make_fixture`) must open with the same content;
  - a newer `format_version` is refused (data dir and backup).
  - **No `kivy-time admin migrate` command yet:** with one format there is nothing to migrate. Add it with format 2 (backup → convert into a new dir → swap; restore already builds a new dir and swaps).
- **Stats:** `GET /v1/admin/stats` adds `shards: [{rev, durable_rev, flush_lag_revs, keys, entries, pending, events}]`. `compact` stays an alias of `snapshot`.
  - Not done: memory, sub lag and scheduler queue depth, and per-shard stats in the binary protocol / CLI. Add when an operator needs them.

### P14: Client SDK and examples (`kivy-time-client`, `examples/`)
**`kivy-time-client`:**
- cargo features `socket`, `http`, `embedded` (an HTTP-only user doesn't pull in kivy-time-core)
- async API, typed `Value`, `Nanos` ↔ jiff conversions
- streams with auto-reconnect + resume (event id), honour credit-based flow control
- retry/backoff for `OVERLOADED` / `UNAVAILABLE` / `RATE_LIMITED`, plus Idempotency-Key helpers
- the CLI is rebuilt on top of kivy-time-client
- semver-checks in CI

**Examples:**
- `rust/` (embedded + client)
- `python/` (httpx + SSE, redis-py incl. `KT.SUB.READ`, a webhook receiver using `standardwebhooks`)
- `node/` (fetch + EventSource with a ticket, ioredis, a webhook receiver)
- `shell/` (curl, redis-cli, CLI)

**Done when:** client integration tests pass, and every example runs in CI against a fresh server.

**Built in P14 (rev 3): client SDK and examples.**
- **`kivy-time-client`:**
  - `Backoff` (exponential, jitter) + `retry(b, f)` on `ClientError::is_transient` (`OVERLOADED`, `UNAVAILABLE`, `RATE_LIMITED`, `TIMEOUT`, a lost connection).
  - `Client::write_retry` resends only the ops that failed transiently. Documented as for repeat-safe ops: the socket protocol has no idempotency keys.
  - `Resume`: a watch that reconnects with backoff and resumes from its cursor. Tested across a real server restart; a mutation without the cursor advance repeats the event.
  - Credit flow control was already in `Watch`. `kivy_time_core` is re-exported (types, `Nanos` ↔ jiff, embedded `Db`). The CLI already ran on `kivy-time-client`.
- **Not done:**
  - No `socket` / `http` / `embedded` cargo features: there is no Rust HTTP client to split off, and the types come from `kivy-time-core`. Add an HTTP client and the split when a Rust user needs HTTP.
  - `cargo-semver-checks`: nothing is published yet (P15).
- **Examples** (`examples/`), dependency-free:
  - Rust: `embedded`, `client` (cargo examples of `kivy-time-client`).
  - Python (stdlib): HTTP + `Idempotency-Key` on `/v1/batch` + SSE; RESP `KT.SUB.READ`/`ACK` with an inlined RESP client; a Standard Webhooks receiver (HMAC check inlined).
  - Node: `fetch` + ticket + WebSocket (Node has no global `EventSource`); RESP over `net`; a webhook receiver.
  - Shell: curl (+SSE), the CLI, redis-cli.
  - `httpx` / `redis-py` / `standardwebhooks` / `ioredis` equivalents are named in the README instead of required.
- **`examples/run.sh`:** a fresh server with a token, HTTP, RESP and two webhook endpoints (`allow_hosts = ["127.0.0.1"]`); runs every example and skips missing runtimes.
  - CI job `examples` (Node 24, `redis-tools`).
  - Locally 10/11 pass; redis-cli is not installed here, so `shell/redis-cli.sh` has only been written, not run.
  - A wrong webhook secret fails the receiver (mutation-checked).
- **Doc fix:** the replay header is `Idempotent-Replayed` (docs said `Idempotency-Replayed`), and idempotency keys apply to `/v1/batch` and `/v1/txn` only.

### P15: Operations, packaging, release, docs
**systemd** (`kivy-time.service` and a user variant):
- `Type=notify`, `Restart=always`, `LimitNOFILE=1048576`
- `User=kivy-time` (or `DynamicUser=yes`), `StateDirectory=kivy-time`, `RuntimeDirectory=kivy-time`, `UMask=0077`
- hardening:
  - `NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome`, `PrivateTmp`, `PrivateDevices`
  - `ProtectKernelTunables/Modules/Logs`, `ProtectControlGroups`
  - `RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6`, `RestrictNamespaces`, `LockPersonality`
  - `CapabilityBoundingSet=` (empty), `SystemCallFilter=@system-service` (+ io_uring syscalls when that feature is enabled)
  - `RestrictRealtime=yes` **only when realtime is off**; when it's on: `AmbientCapabilities=CAP_SYS_NICE`, `LimitRTPRIO`
- check the score with `systemd-analyze security`, and record it
- `kivy-time.socket` for socket activation

**Docker:**
- cargo-chef layer caching, musl static build with mimalloc
- `distroless/static` base, non-root, `/data` volume
- `HEALTHCHECK ["/kivy-time","health"]` (exec form)
- docs note that Docker's default seccomp profile disables io_uring
- `docker-compose.yml` with Prometheus + Grafana dashboard
- multi-arch images built natively (amd64 + arm64 runners) and pushed to ghcr.io

**Packaging:**
- `PKGBUILD` following the Arch Rust guidelines: `prepare` sets `RUSTUP_TOOLCHAIN=stable` and runs `cargo fetch --locked --target …`; `build` runs `cargo build --frozen --release`; `check` runs `cargo test --frozen`
- `nfpm.yaml` → .deb/.rpm

**Release:**
- tooling moved here from P0: `dist init` (generates release.yml), `release-plz.yml`, cargo-semver-checks for kivy-time-core / kivy-time-client, typos + cargo-shear + llvm-cov + musl test job in CI, CONTRIBUTING.md, SECURITY.md, CHANGELOG.md
- release-plz opens the version/changelog PR; a tag starts the `dist` workflow (tarballs gnu/musl × x86_64/aarch64, checksums, SBOM, `cargo auditable`, attestations) and docker.yml
- reproducible builds: `--remap-path-prefix`, `SOURCE_DATE_EPOCH`
- protocol, on-disk format and HTTP API versions are tracked separately from the crate version and documented

**Docs:**
- every `docs/*.md`, including durability.md (exact guarantees per mode, fsync policy, btrfs) and tuning.md (CPU isolation, memory budget, filesystem choice)
- README quickstart, generated config reference, man pages, completions

**Done when:**
- `systemctl --user` restart keeps the data
- the hardening score is recorded
- the container health check passes
- the PKGBUILD builds in a clean chroot (`extra-x86_64-build`)
- a release dry-run produces every artifact

**Built in P15 (rev 3): operations, packaging, release, docs.**
- **systemd** (P15a, `522d45f`): `kivy-time.service` (DynamicUser, no capabilities, `@system-service` minus `@privileged @resources`) scores **1.1 OK** in `systemd-analyze security`. `kivy-time-user.service` checked: `Type=notify` start, and `systemctl --user restart` keeps the data.
  - No `kivy-time.socket`: socket activation needs inherited fds, which means `unsafe`. The clients' retry and `Resume` cover the restart gap.
  - `RestrictRealtime=yes` stays until `realtime_priority` is applied.
- **Docker:**
  - cargo-chef, a static musl build with mimalloc (new `mimalloc` feature on kivy-time-cli), `distroless/static:nonroot`, the `/data` volume, an exec-form `HEALTHCHECK`. The image is 35 MB.
  - Checked: healthy after 6 s; a write survives `docker restart`.
  - Compose with Prometheus and Grafana: the target is up and the 8-panel "kivy-time" dashboard loads.
  - `docker.yml` builds amd64 and arm64 natively, by digest, checks the health check, and merges the tags on ghcr.io. Not run: it needs a tag push.
- **Metrics:** per-shard `kivy_time_shard_rev`, `kivy_time_shard_durable_rev`, `kivy_time_keys`, `kivy_time_entries`, `kivy_time_pending_entries` and `kivy_time_events_retained`, sampled on each scrape.
- **Packaging:**
  - `packaging/arch/PKGBUILD` follows the Rust guidelines, plus `options=(!lto)`: makepkg's LTO turns aws-lc-sys's C into GCC LTO objects that rust-lld can't link. makepkg with `check()` passes locally.
  - `packaging/nfpm.yaml`: the .deb and .rpm built via the `goreleaser/nfpm` image, with the binary, both units, 50 man pages, completions and licenses.
  - Not done: the clean-chroot build (`extra-x86_64-build`), because devtools isn't installed here.
- **Release:**
  - `dist-workspace.toml`: gnu and musl × x86_64 and aarch64, sha256, `cargo-auditable`, CycloneDX SBOM, attestations. `release.yml` is generated (`dist generate`).
  - Local dry run (host target): the tarball and checksums verify, and the binary has the auditable section. The SBOM tool works on its own (291 components), but dist's local global build didn't write the file; CI's global job is the real check.
  - `release-plz.toml` is git-only (nothing on crates.io): one `v<version>` tag and one CHANGELOG for the workspace. The tag must start dist and docker, so the release job needs a `RELEASE_PLZ_TOKEN` secret.
  - CI gained typos (with `_typos.toml`), cargo-shear (which removed unused `hyper` and `kivy-time-proto` deps), cargo-semver-checks against the last `v*` tag (skips until one exists), llvm-cov, and a musl test job.
  - Not done: reproducible-build flags (`--remap-path-prefix`, `SOURCE_DATE_EPOCH`). Add them via dist's build setup once releases are compared byte for byte.
- **Docs:**
  - README quickstart (every command run), CONTRIBUTING, SECURITY, CHANGELOG, and `docs/versioning.md` (crate, protocol 1, format 1, HTTP v1).
  - `docs/operations.md`: systemd and Docker sections.
  - The config reference (test-checked against defaults), man pages and completions already existed.
- **Bugs found on the way:**
  - **Every restart left one more preallocated WAL segment per shard** (64 MiB × 16): recovery resumed in the writer's empty spare and made another. Recovery now drops an all-zero trailing spare. Test: `restarts_do_not_pile_up_segments` (7 segments before the fix, 2 after).
  - **A refused Unix peer could exit 0:** the server sends its error and closes; if the client's `Hello` write lost that race it got `EPIPE`, which the CLI treated as a closed stdout. The client now reads the server's error after a failed write, and the CLI's broken-pipe exit applies only to non-client errors. Found as a flaky e2e test under makepkg: 2 of 12 concurrent runs before the fix, 0 of 36 after.
  - `examples/run.sh` runs its server with 2 shards and 1 MiB WAL segments: each run had put about 2 GB on tmpfs.
  - The scheduler tests failed on a real disk (btrfs) and passed on tmpfs: every open zero-filled 64 MiB segments while timings were measured. They now use 1 MiB segments. `lateness_smoke` counts only events stored before they were due (under load the write itself made them late, by up to 1.7 s) and allows p99 < 50 ms (was 5 ms).
  - More tests assumed tmpfs speed. Every test server (http, resp, webhooks, client, CLI e2e, subs) now uses 1 MiB WAL segments, and two tight margins were widened: a 30 ms → 300 ms ack wait in `ack_redeliver_dlq`, and the long-poll bound in `stream_cap_and_subscriptions` from 2 s of a 3 s wait to 5 s of 10 s. The suite now runs with `TMPDIR` on btrfs as well as on tmpfs.
  - **Open for P16:** on btrfs with COW, fire lateness shows about 30 ms p99 spikes in roughly 1 run in 3. The shard's `pwrite` waits behind the flusher's fsync of the same segment. Measure it with NOCOW and on ext4/xfs, and consider writing to a segment the flusher isn't syncing.

### P16: Hardening, performance, v1.0
- **Fuzzing:** targets frame, handshake, resp, wal, snapshot, cron, time_parse, http_json. Nightly `fuzz.yml` runs each for 10 minutes; the corpus is committed.
- **Linearizability:** `tests/lin` records concurrent get/set/cas histories from the e2e harness and checks them with the stateright `LinearizabilityTester`.
- **Soak and chaos:**
  - a 24h loadgen soak (mixed reads, writes, watch, subs, webhooks) tracking memory, fds and latency; no growth trend allowed
  - chaos during the soak: SIGKILL, LazyFS fault injection, ENOSPC, slow disk (host tools only, **no VMs**)
- **Performance:**
  - `perf` + flamegraphs
  - tune batch sizes, allocator, imbl node layout, KeyId interning
  - CI regression benches with `gungraun` (instruction counts, stable on shared runners); criterion for local wall-clock numbers
  - results go in docs/benchmarks.md
- **Security review:**
  - `cargo geiger` per crate; review every `unsafe` block
  - token handling, SSRF matrix, limits on every input, `cargo deny`, the systemd score
  - threat model in docs/security.md (OWASP API Top 10 mapping)
- **v1.0:** every "done when" passes, docs complete, release-plz 1.0.0, tag `v1.0.0`.

**Built in P16a (rev 3): fuzzing, linearizability, security review.**
- **Fuzzing** (`fuzz/`, its own workspace, nightly + cargo-fuzz): frame, handshake, resp, wal, snapshot, cron, time_parse, http_json.
  - WAL and snapshot targets start behind the CRC (a fuzzer can't forge one) and drive the public `codec::Dec` record decoders.
  - frame and wal also check that decode → encode → decode is stable.
  - `fuzz.yml` runs each target for 10 minutes nightly. The minimized corpus (~10k files, 1.3 MB) is committed. `just fuzz [secs]` runs them locally.
  - The first minute found 3 real bugs plus 1 wrong target assertion (`next_civil` is at-or-after); each fix has a regression test:
    - **`unhex` panicked on a multi-byte char** (any HTTP client could trigger it), and it accepted `+f` as a hex byte.
    - **A huge `gps:WEEK,SOW` overflowed:** a panic in debug, a silently wrapped time in release.
    - **RESP inline commands** were limited by length but not by argument count.
  - After the fixes, 3 minutes per target found nothing (2 to 11 M runs each).
- **Linearizability** (`crates/kivy-time-client/tests/lin.rs`, stateright `LinearizabilityTester`, custom get/set/cas register spec):
  - 3 clients × 6 ops per round over 100 rounds, against a real server over the socket.
  - The test asserts the histories exercised both CAS outcomes and real reads. On the first try only 11 of 467 CAS succeeded; the value domain was narrowed to fix that.
  - Mutation check: a stale read is caught in 0.01 s.
  - Rounds stay small because rejecting a history means trying every order: 4 × 12 never finished rejecting.
- **Security review:**
  - **The one `unsafe` block (io_uring) could free a buffer still owned by the kernel.** A failed or interrupted `submit_and_wait` returned with the entry still queued or in flight; the next call on that thread's ring submitted it and consumed its completion. Now `EINTR` is retried, an entry the kernel never took is dropped with the ring, and an entry in flight whose wait fails aborts the process. A failpoint regression test fails without the fix.
  - Token handling (sha256 at rest, constant-time comparison against every entry), the SSRF matrix (incl. mapped, 6to4 and NAT64 IPv6, DNS rebinding, no redirects) and input limits were reviewed: no changes needed.
  - **The socket has no token or scope checks:** peer credentials grant full access. Documented as the design (like PostgreSQL `peer` auth). `docs/protocol.md` had said tokens would come "in P9".
  - `docs/security.md`: trust boundaries, defenses, OWASP API Top 10 (2023) mapping, and what isn't covered (mTLS, encryption at rest, audit log).
  - **`cargo deny` had been failing** (never run locally; the CI job would have failed): `crc32fast` arrives through `flate2` (now allowed only via that wrapper), 0BSD and CDLA-Permissive-2.0 weren't on the allow-list, and path dependencies between our own crates counted as wildcards. It passes now.
- **Not done:** `cargo geiger` (only one module of ours uses `unsafe`, and it was reviewed by hand; dependencies' `unsafe` wasn't audited). Soak/chaos, performance work and v1.0 are next (P16b, P16c).

**Built in P16b (rev 3): soak, chaos, performance.** Numbers are in docs/benchmarks.md (round-trip latency, plan targets, soak and chaos).
- **Latency** (`kivy-time-cli/tests/latency.rs`, the real server): socket get p99 21.6 µs (target < 30), HTTP get p99 49.2 µs (target < 200). Every plan target is met except RESP at `-P 16` (0.77M/s; 1.04M/s at `-P 64`).
- **Soak** (`kivy-time-cli/tests/soak.rs`, `KIVY_TIME_SOAK_SECS`): `soak_steady` runs mixed load (group writes, fires, a watch, a durable subscription, socket and HTTP reads) and fails on RSS or fd growth. 15 minutes instead of 24 h.
  - A glibc build creeps (26 → 41 MiB) while entries and retained events stay flat. A jemalloc heap profile shows the live heap flat (263 KB of churn), and a mimalloc build levels off, so it's allocator retention, not a leak.
  - Retained fired events (1 h window by default) cost about 330 bytes each.
- **Chaos:**
  - `soak_sigkill`: more than 120 SIGKILL/restart cycles in 5 minutes, no acknowledged write lost.
  - `tests/chaos/enospc.sh`: a real full disk (tmpfs in an unprivileged user + mount namespace, no root, no VM). Clean errors, the server stays up, every acknowledged write survives a move to a bigger disk.
  - The script's first version wrongly counted writes after the first failure as acknowledged, which looked like data loss. The WAL files showed the "lost" writes had failed on the full shard.
- **btrfs fire lateness (open since P15):** explained, not fixed. A probe showed a `pwrite` waits while another thread `fdatasync`s the same file, even with NOCOW (p99.9 0.9 ms, max 8.5 ms). Writing to a different file never waits. Fire decisions run on the shard writer, so they inherit the wait. Documented in tuning.md; ext4/xfs not measured (no root to mount them).
- **Tried and dropped:** merging pipelined socket `Write`s into one submit. About 50 requests shared each submit, but throughput stayed at about 270k ops/s, so the per-request cost is elsewhere. A regression test for per-request results under pipelining stays.
- **Not done:**
  - `perf`/flamegraphs: `perf` isn't installed.
  - Tuning of imbl node layout and KeyId interning: nothing measured points at them.
  - gungraun CI benches.
  - LazyFS and slow-disk (dm-delay) chaos: need tools or root not present; never in a VM.
  - The 24 h soak: the harness takes any length (`KIVY_TIME_SOAK_SECS=86400`).

**P16c (rev 3), v1.0 audit, in progress: every "done when", checked again.**
- **Checked now:**
  - `promtool check metrics` (prom/prometheus image) passes on a live `/metrics`, and every documented metric is present except `kivy_time_deliveries_total`, which appears after the first webhook delivery.
  - `examples/shell/redis-cli.sh` passes with `valkey-cli`; `COMMAND DOCS` replies with an empty map, and clients fall back to plain completion.
  - CGPM Resolution 5 is re-checked against the BIPM CCTF president's statement; docs/formats.md is unchanged apart from the source.
- **Met with a stand-in** (recorded in each phase's notes):
  - loom → real-thread tests (P3) and a wake stress test (P7)
  - shuttle → the same stress test (P7)
  - the stateright ack model → a randomized ack/nack/claim/restart test (P7; stateright is used for linearizability in P16a)
  - the 24 h soak → 15 minutes
- **Not met:**
  1. ~~LazyFS power-loss tests (P4, P12)~~ **done in P16c:** `tests/chaos/lazyfs.sh` (container, CI job) covers memory, vlog and fjall in group and async mode with zero loss. A no-fsync mutant is caught.
  2. **RESP `-P 16` ≥ 1M ops/s (P11).** Still not met. Profiled (samply):
     - On btrfs the cap is async backpressure (fsyncs slower than `max_unflushed_age_ms`): 0.44M/s, or 0.70M with the limit raised.
     - On tmpfs it reaches 0.80M/s after a time-parse fast path (+5–13%).
     - What's left is malloc contention (about 10%), syscalls and the shard fan-out. The JSON part is small for small writes: about 0.4 µs of 10.5 µs of server CPU per `KT.SET`.
     - JSON pass (P16c): each JSON value is parsed once (`to_raw_value`), RESP write replies are written directly, and `hex` uses a lookup table. A 1 KB `TYPE json` write uses 11% less CPU. SIMD JSON (simd-json, sonic-rs) and simdutf8 were measured and not adopted; docs/benchmarks.md "JSON" has the numbers.
  3. ~~Redis client matrix (P11)~~ **done in P16c:** `tests/clients/run.sh` (CI job `clients`). All five pass.
  4. **One op per request ≥ 1M ops/s on one connection (P8).** 0.27M/s; the target holds only with batching (2.2M/s at 64 ops/request).
  5. **Clean-chroot PKGBUILD build (P15).** Needs devtools and root.
  6. **Linear write scaling to the core count (P5).** Linear to 4 shards, then it flattens (2.57M/s at 16).
  7. ~~Official Standard Webhooks check in CI (P10)~~ **done in P16c:** CI installs the package, and the test fails instead of skipping when `STANDARDWEBHOOKS_PYTHON` is set.
- **Before tagging `v1.0.0`:** the repository has never been pushed (`origin/main` doesn't exist and there are no GitHub credentials here), so no CI job has run yet, P0's "CI passes on the first push" included. Order: push `main`, get every CI job green, then bump to 1.0.0 (release-plz PR, or a `chore: release` commit) and tag `v1.0.0`. The tag starts dist and the Docker workflows.

---

## Testing strategy (applies to every phase)
| Kind | Tool | Where |
|---|---|---|
| unit, doctests | nextest, `cargo test --doc` | next to the code |
| property / state machine | proptest | store, merge, cron, time, codecs |
| concurrency models | loom (small), shuttle (randomized) | publish/reply, scheduler wake, writer/router |
| protocol models | stateright | durable subs ack/redelivery |
| linearizability | stateright LinearizabilityTester | tests/lin |
| crash consistency | LazyFS, `fail` failpoints, SIGKILL, optional dm-log-writes | tests/crash |
| integration / e2e | assert_cmd, real binary, temp dirs, random ports | crates/*/tests, tests/e2e |
| fuzzing | cargo-fuzz | fuzz/ |
| differential | croner (cron) | schedule tests |
| benchmarks | criterion (local), gungraun (CI) | benches, tools/loadgen |
| soak / chaos | loadgen + fault tools | tests/soak |
- Coverage ≥ 85% lines for kivy-time-core. Every bug fix comes with a regression test.

## Performance targets
| Path | Target |
|---|---|
| read from snapshot in memory | < 1µs |
| socket get round trip | < 30µs p99 |
| HTTP get round trip | < 200µs p99 |
| writes, `async`, pipelined socket / embedded | ≥ 2–5M/s across shards (checked from P3) |
| durable writes, `group`, NVMe | ≥ 500k/s across shards |
| RESP pipelined `KT.SET` | ≥ 1M/s |
| event lateness (fire decision) | p99 < 50µs stock Linux; ~µs with isolated CPU + SCHED_FIFO / PREEMPT_RT |
| recovery replay | ≥ 1M records/s |

## Known limits (documented in README / durability.md)
- Exact-nanosecond firing is impossible on a general-purpose OS. Events report measured lateness; only p99 is a target.
- `async` durability: no loss on a process crash, but up to `max_unflushed_age` of acknowledged writes can be lost on power loss. Use `group`/`sync` per request when that matters.
- An fsync failure stops the shard and restarts the process (data safety over availability).
- Time is POSIX: `:60` can't be stored (jiff clamps it). Leap-smeared NTP hosts shift event times by up to ±0.5s around past leap seconds. TAI/GPS/JD:tt depend on the embedded leap-second table.
- Multi-key transactions are single-shard (use hash tags).
- Precise scheduling needs Linux; io_uring may be disabled by the kernel, a container or systemd (falls back automatically).
- History keys without retention grow without bound (warned in docs; the memory budget enforces a cap).

## Documentation pass (2026-12-07)
Diátaxis docs under `docs/` with an index (`docs/README.md`); new getting-started, install, concepts, architecture, sdk, errors, troubleshooting, upgrade, glossary and testing pages; the reference pages filled in. Where a page promised behaviour the code lacked, the code was changed (serve `--wal-recovery`, day units, `watch prefix*`, flag > env > profile, memory budget, slow-op and access logs, WAL warnings, periodic retention sweep, socket limits, idempotency slot release, SSE end on a deleted sub, RESP token reload and scoped counts, OpenAPI gaps, fjall `admin verify`), except `durability.flush_interval_ms`, which was removed (a flush delay benchmarked slower). `kivy-time-client` and `kivy-time-proto` are fully documented (`missing_docs`, rustdoc `-D warnings` in CI). `crates/kivy-time-cli/tests/docs.rs` keeps cli.md, resp.md, http.md, errors.md, the index and relative links in step with the code. Still open: `scheduler.realtime_priority` (needs `sched_setscheduler`, which means `unsafe` or a new dependency); no metric for fire lateness, request rates or RSS.

## Milestones
| Milestone | Phases | Result |
|---|---|---|
| **M1: local database** | P0–P8 | durable, sharded, scheduled, CLI over socket |
| **M2: service** | P9–P11 | HTTP, webhooks, hooks, Redis protocol; ready for other projects |
| **M3: complete** | P12–P14 | fjall, vlog, io_uring, backup/restore/migrate, client SDK, examples |
| **M4: v1.0** | P15–P16 | packaged, released, documented, fuzzed, linearizability-checked, soak-tested |

## Definition of done (v1.0 end-to-end)
1. `just ci` passes:
   - fmt, clippy, typos, shear
   - nextest + doctests, loom/shuttle, crash (LazyFS + failpoints), e2e, lin
   - deny, coverage ≥ 85% (core), OpenAPI diff, semver-checks
2. `just bench`: targets met or the gap documented in benchmarks.md.
3. Fresh machine: install the package, `systemctl --user enable --now kivy-time`, then:
   - `kivy-time set a "2026-12-10T15:00:00.000000123Z" --value-json '{"x":1}'`, then `kivy-time get a --time-format ns -o json` shows the exact time and value
   - `kivy-time set tick +2s --every 1s --history --max-entries 10`; `curl -N -H "Authorization: Bearer $T" localhost:PORT/v1/watch?filter=tick` shows due events with `late_by_ns`
   - `redis-cli -p 6380 SUBSCRIBE kt:due:tick` gets the same events; `KT.SUB.READ` + `KT.ACK` work for a durable sub
   - a registered webhook receives deliveries that pass the official Standard Webhooks verifier; a private-IP URL is refused
4. Under load:
   - SIGKILL → zero acknowledged writes lost, in every mode
   - LazyFS power-loss → zero `group`/`sync` loss; `async` loss ≤ `max_unflushed_age`
5. Backup under load → restore elsewhere → `kivy-time admin verify` passes; the export diff is empty.
6. 24h soak: no memory or fd growth; p99 latencies stable.
7. Docs: the quickstart works exactly as written; every config key, route, command, metric and error code is documented.

---

## Research changelog (rev 2)
Severity: C = critical, I = important. Each line lists the change and the finding behind it.

**Storage / durability**
- C: CRC32C must use the `crc32c` crate, and the CRC covers `len` (`crc32fast` computes CRC32/IEEE) ([crc32c](https://docs.rs/crc32c), [LevelDB log format](https://github.com/google/leveldb/blob/main/doc/log_format.md))
- C: an fsync error is fatal and never retried (fsyncgate) ([Postgres wiki](https://wiki.postgresql.org/wiki/Fsync_Errors), [LWN](https://lwn.net/Articles/752063/))
- C: directory fsync after every create / rename / delete ([fsync(2)](https://man7.org/linux/man-pages/man2/fsync.2.html), [danluu](https://danluu.com/file-consistency/))
- C: recovery tells a torn tail apart from corruption in the middle; quarantine; rev continuity check ([RocksDB WAL recovery modes](https://github.com/facebook/rocksdb/wiki/WAL-Recovery-Modes))
- C: WAL kept back to the oldest snapshot; snapshot footer
- C: `write()` right away + separate flusher; time- and byte-bounded loss; `durable_rev`; LazyFS for power-loss tests (SIGKILL alone proves nothing) ([Redis persistence](https://redis.io/docs/latest/operate/oss_and_stack/management/persistence/), [LazyFS](https://github.com/dsrhaslab/lazyfs))
- I: zero-fill or recycle segments instead of `fallocate`; seg_seq + salt in each frame ([Postgres WAL settings](https://www.postgresql.org/docs/current/runtime-config-wal.html), [RocksDB WAL format](https://github.com/facebook/rocksdb/wiki/Write-Ahead-Log-File-Format))
- I: NOCOW WAL directory on btrfs ([btrfs(5)](https://man.archlinux.org/man/btrfs.5.en))
- I: leader/follower group commit; aligned buffers dropped; `sync_file_range` used only for snapshots
- I: io_uring runtime fallback ([kernel sysctl](https://docs.kernel.org/admin-guide/sysctl/kernel.html))
- I: fjall 3 API and its own KV separation ([fjall](https://docs.rs/fjall/latest/fjall/))
- I: values written inside the WAL, vlog built at snapshot time ([WiscKey](https://www.usenix.org/system/files/conference/fast16/fast16-papers-lu.pdf))
- I: barrier-consistent backup; feature-flag format versioning; migration into a new directory

**Concurrency / scheduler / events**
- C: `im` → `imbl` (RUSTSEC-2026-0248, RUSTSEC-2023-0126) ([advisory](https://rustsec.org/advisories/RUSTSEC-2026-0248.html))
- C: scheduler = epoll(timerfd ABSTIME|CANCEL_ON_SET + eventfd) + spin, because `clock_nanosleep` can't be woken by an fd ([timerfd_create(2)](https://man7.org/linux/man-pages/man2/timerfd_create.2.html))
- C: durable subs read from the retained WAL; event id `(shard,rev)`; nack/backoff/claim/groups/DLQ/ordering ([JetStream consumers](https://docs.nats.io/nats-concepts/jetstream/consumers), [XAUTOCLAIM](https://redis.io/docs/latest/commands/xautoclaim/))
- C: reply after the snapshot is published (read-your-writes); etcd-style `mod_rev` (no ABA) ([etcd revisions](https://etcd.io/docs/v3.5/learning/api/#revisions))
- C: writer + fsync on dedicated threads, fed by `recv_many` ([tokio recv_many](https://docs.rs/tokio/latest/tokio/sync/mpsc/struct.Receiver.html#method.recv_many))
- I: KeyId interning, boxed cold fields, benches moved to P3
- I: arc-swap `load` vs `load_full` vs `Cache` ([arc-swap performance](https://docs.rs/arc-swap/latest/arc_swap/docs/performance/index.html))
- I: frozen xxh3 + exact Redis hash-tag rule ([cluster spec](https://redis.io/docs/latest/operate/oss_and_stack/reference/cluster-spec/#hash-tags))
- I: tuple cursor with SCAN-like guarantees
- I: priority lane for Fired ops, batched firing, two latency metrics
- I: RT/isolcpus tuning docs ([LWN deadline servers](https://lwn.net/Articles/990750/), [no_hz](https://docs.kernel.org/timers/no_hz.html))
- I: POSIX REALTIME, not CLOCK_TAI; smear documented
- I: EventRouter with bounded per-subscriber queues instead of broadcast
- I: exact cron DST and DOM/DOW rules; croner as test oracle ([cron(8)](https://man7.org/linux/man-pages/man8/cron.8.html), [jiff Disambiguation](https://docs.rs/jiff/latest/jiff/tz/enum.Disambiguation.html))
- I: loom / shuttle / stateright testing ([loom](https://github.com/tokio-rs/loom), [shuttle](https://github.com/awslabs/shuttle), [stateright](https://docs.rs/stateright))

**Protocols / API / security**
- C: webhook SSRF protection ([Standard Webhooks spec](https://github.com/standard-webhooks/standard-webhooks/blob/main/spec/standard-webhooks.md), [smokescreen](https://github.com/stripe/smokescreen))
- C: axum route `{entry_id}` (one parameter per segment) plus percent-encoded keys ([matchit](https://docs.rs/matchit/latest/matchit/))
- C: durable subs over RESP use a Streams-style READ/ACK, not pub/sub ([Redis pub/sub](https://redis.io/docs/latest/develop/interact/pubsub/), [RESP3](https://github.com/redis/redis-specifications/blob/master/protocol/RESP3.md))
- I: RESP client handshake compatibility (HELLO, CLIENT SETINFO, INFO, COMMAND DOCS), WRONGPASS ([HELLO](https://redis.io/docs/latest/commands/hello/))
- I: RESP limits, cross-protocol guard, TLS, `KT.` prefix, own parser ([Redis security](https://redis.io/docs/latest/operate/oss_and_stack/management/security/))
- I: RFC 9457 errors plus 412/415/422/429/504 ([RFC 9457](https://www.rfc-editor.org/rfc/rfc9457))
- I: ETag/If-Match CAS, Idempotency-Key ([IETF draft](https://datatracker.ietf.org/doc/draft-ietf-httpapi-idempotency-key-header/))
- I: SSE keep-alive / reset / headers; WS origin / ping / limits; browser tickets; streaming routes kept out of timeout layers ([WHATWG SSE](https://html.spec.whatwg.org/multipage/server-sent-events.html))
- I: hyper header timeouts against slowloris; per-token caps ([OWASP API Top 10](https://owasp.org/API-Security/editions/2023/en/0x11-t10/))
- I: OpenAPI generated with utoipa ([utoipa-axum](https://docs.rs/utoipa-axum))
- I: Standard Webhooks signing; Svix retry schedule ([Svix retries](https://docs.svix.com/retries))
- I: protocol handshake, credit flow control, Cancel; custom protocol kept over gRPC ([Postgres protocol flow](https://www.postgresql.org/docs/current/protocol-flow.html))
- I: systemd hardening list and the RestrictRealtime conflict ([systemd.exec](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html))
- I: token format with checksum, TLS reload ([GitHub token formats](https://github.blog/engineering/platform-security/behind-githubs-new-authentication-token-formats/))
- I: Prometheus naming; OTel feature ([Prometheus naming](https://prometheus.io/docs/practices/naming/))
- I: CLI flag clashes fixed (`--value-json`, `--time-format`, `-o`; `KIVY_TIME_TOKEN` instead of `--token`)

**Dependencies / time / tooling**
- C: cargo-deny would fail with `im` → imbl (MPL-2.0 allowed)
- I: leap seconds abolished from 2027 (news coverage of the 28th CGPM; **check in P2**) ([IERS Bulletin C](https://hpiers.obspm.fr/iers/bul/bulc/bulletinc.dat), [IANA leap-seconds.list](https://data.iana.org/time-zones/tzdb/leap-seconds.list))
- I: `Nanos` defined as POSIX time ([POSIX 4.19](https://pubs.opengroup.org/onlinepubs/9799919799/basedefs/V1_chap04.html#tag_04_19))
- I: JD/MJD scale UTC vs TT ([IERS](https://www.iers.org/IERS/EN/Science/Recommendations/resolutionB1.html))
- I: GPS weeks ([IS-GPS-200](https://www.gps.gov/technical/icwg/IS-GPS-200N.pdf))
- I: RFC 5322 / 9557 naming ([RFC 9557](https://www.rfc-editor.org/rfc/rfc9557))
- I: jiff `tzdb-bundle-always`; reuse jiff `friendly` ([jiff features](https://docs.rs/jiff/latest/jiff/#crate-features))
- I: `resolver = "3"`, `[lints] workspace = true` ([cargo resolver](https://doc.rust-lang.org/cargo/reference/resolver.html#resolver-versions))
- I: edition 2024 `set_var` is unsafe → env map ([edition guide](https://doc.rust-lang.org/edition-guide/rust-2024/))
- I: MSRV 1.95 (set by quick_cache) + latest-stable CI job
- I: dist + release-plz + semver-checks ([dist](https://opensource.axo.dev/cargo-dist/))
- I: mimalloc always on for musl
- I: Docker exec-form healthcheck, cargo-chef, seccomp note
- I: PKGBUILD conventions ([Arch Rust guidelines](https://wiki.archlinux.org/title/Rust_package_guidelines))
- I: no direct tokio-tungstenite dependency (version clash with axum); single rustls crypto provider
- I: cargo-audit dropped (deny covers it); nextest + doctests; cargo-shear; typos; gungraun for CI benches

**Still to verify during implementation:** the final adopted BIPM CGPM-2026 Resolution 5 text (press coverage and the draft confirmed it in P2; re-check before v1.0); write throughput on disk: 1.6M/s steady at 16 shards on a SATA SSD, below the 2–5M/s target that tmpfs reaches (P5); segment recycling would halve the bytes written; fjall `KvSeparationOptions` behaviour under our workload (P12); WAL power-loss behaviour under LazyFS (P4 left it untested: LazyFS is not installed).
