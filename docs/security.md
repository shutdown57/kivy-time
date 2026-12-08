# Security

How kivy-time defends each surface, mapped to the OWASP API Security Top 10
(2023). Reporting a vulnerability: [SECURITY.md](../SECURITY.md).

## Trust boundaries

| Surface | Who can reach it | Authentication |
|---|---|---|
| Unix socket | local processes | peer credentials only (`[unix] peer_uids` / `peer_gid`; default: the server's own uid and root). An allowed peer has full access, like PostgreSQL's `peer` auth; tokens and scopes apply to HTTP and RESP. For scoped local access, use HTTP on loopback with a scoped token. |
| HTTP | the network, if `[http] listen` is not loopback | bearer tokens; a non-loopback listener without tokens is refused at startup |
| RESP | the network, likewise | `AUTH <token>` (same tokens) |
| Webhooks (outbound) | the receivers you configure | Standard Webhooks HMAC-SHA256 signatures |
| Hooks (`[[hooks]]`) | commands you configure | run as the server's user, under the systemd sandbox |
| Data directory and backups | the server's user | none; treat as trusted, but decoding never trusts it (below) |

## Defenses

- **Tokens:**
  - Only the sha256 of each token is stored. A request's token is hashed, then compared in constant time against every configured hash, so timing reveals neither which token matched nor how much of one.
  - Tokens carry a checksum, so malformed ones are rejected before hashing.
  - A token is `kt_` plus 36 base62 characters, the last 6 a crc32c checksum, so typos and leaked tokens are easy to spot. Tokens made before the rename (`loop_...`) are still accepted.
  - Scopes are `read` / `write` / `admin`, each optionally limited to a key prefix.
  - Per-token rate limits (`rate_per_sec`, `burst`).
  - Browsers get one-time tickets (`POST /v1/tickets`, 30 s) for WebSocket and SSE, so long-lived tokens never go into URLs.
  - A reload (SIGHUP or `POST /v1/admin/reload`) applies to open connections too: a RESP connection whose token was removed loses access at its next command or pub/sub message, and an anonymous connection must `AUTH` once tokens exist. HTTP checks the token on every request; SSE and WebSocket streams opened before the reload keep running until they close.
  - `GET /v1/admin/config` (admin) shows the tokens' sha256 hashes, not the tokens; webhook secrets are hidden.
- **Input limits:** every input has a limit.
  - `[limits]`: key 1 KiB, value 1 MiB, 1000 ops per txn, 10,000 per batch, list pages of 10,000. They apply to HTTP, RESP and the socket alike.
  - Socket frames: 16 MiB.
  - Memory: optional `limits.memory_budget_bytes` refuses writes that add data with `OVERLOADED` while the process is over it.
  - HTTP: body 8 MiB, headers 16 KiB, header read timeout 10 s, request timeout 30 s, connection, request and stream caps, WebSocket messages of 64 KiB.
  - RESP: multibulk items, inline lines (both count and length), and the query buffer.
  - Connection caps per frontend.
- **SSRF:**
  - Webhook URLs can't reach loopback, private, link-local (cloud metadata), CGNAT, multicast or other special ranges ([webhooks.md](webhooks.md#ssrf-protection) lists them). Every IPv4-mapped, IPv4-compatible and NAT64 address is refused, and 6to4 when its IPv4 address is.
  - Names are checked as they resolve, and the client connects only to the checked addresses, so DNS rebinding can't swap one in later. Redirects are not followed.
  - Exceptions are explicit: `allow_hosts`, or `allow_private`.
  - Response bodies are capped at 64 KiB, and connect and request timeouts apply.
- **Browsers:** WebSocket and SSE check `Origin` against `allowed_origins`; CORS is off unless configured.
- **Memory safety:**
  - `unsafe` is denied workspace-wide. The one exception is io_uring submission (`kivy-time-core/src/uring.rs`, feature `io-uring`).
  - Its invariant is that a buffer stays borrowed until the kernel has finished with it. P16 found and fixed a hole in it: a failed or interrupted wait returned while the request could still be queued or in flight. Now an interrupted wait is retried, a request the kernel never took is dropped together with the ring, and an in-flight request whose wait fails aborts the process.
- **Hostile bytes:** frames, handshakes, RESP, WAL records, snapshot records, cron expressions, time input and JSON input are fuzzed (`fuzz/`, nightly in CI).
  - The decoders return errors and never panic, and length prefixes are checked before allocating.
  - WAL frames and snapshot chunks are CRC32C-checked; snapshots also carry an xxh3 digest.
- **Supply chain:** `cargo deny` (licenses, advisories, bans, sources), `cargo auditable` binaries, CycloneDX SBOMs, build attestations, and `Cargo.lock` honoured in every build.
- **Process:**
  - The systemd unit runs as a `DynamicUser` with no capabilities and a syscall filter; `systemd-analyze security` scores it 1.1.
  - The Docker image is distroless and runs as non-root.
  - Files are created with `UMask=0077`.

## OWASP API Security Top 10 (2023)

| Risk | Status |
|---|---|
| API1 Broken object level authorization | Scopes can be limited to a key prefix (`read:jobs/`). HTTP checks the prefix on every key-addressed route and on each op and condition of a transaction. The socket has no scopes (peer credentials grant full access). |
| API2 Broken authentication | Hashed tokens with constant-time comparison; tickets instead of tokens in URLs; tokens are required to listen beyond loopback; `WRONG_CREDENTIALS` doesn't say which part was wrong. |
| API3 Broken object property level authorization | Responses carry only the key's own data; there are no hidden or internal fields to over-post. |
| API4 Unrestricted resource consumption | The limits above, per-token rate limits, connection, stream and concurrency caps, bounded subscriber queues (slow consumers are disconnected rather than buffered), and `events.replay_max_events`. |
| API5 Broken function level authorization | Every `/v1/admin/*` route (reload, flush, snapshot, compact, backup, stats, info, config, metrics) needs the `admin` scope. `/metrics` is public while `[http] metrics_public = true`, the default; set it to `false` to serve metrics only at `/v1/admin/metrics`. Export, import, verify, restore, reshard and token creation are local CLI commands on the data directory, not API calls. |
| API6 Unrestricted access to sensitive business flows | Not applicable: there are no purchase or sign-up style flows. Rate limits cover bulk misuse. |
| API7 Server-side request forgery | The webhook SSRF guard above. Hooks run only commands from the config file, never from requests. |
| API8 Security misconfiguration | Defaults are safe: loopback listeners, no CORS, a startup refusal for non-loopback without tokens, and `deny_unknown_fields` on the config. `/metrics` is public by default (counts and revisions, never key names); turn `metrics_public` off when the listener is reachable by untrusted clients. |
| API9 Improper inventory management | One versioned API (`/v1/`, [versioning.md](versioning.md)), `docs/openapi.json` checked against the code by a test. |
| API10 Unsafe consumption of APIs | Webhook responses are only read for their status, with a capped size and no redirects; nothing from a receiver is trusted or stored. |

## Not covered

- **TLS client certificates:** use a reverse proxy if you need mTLS.
- **Encryption at rest:** use filesystem or disk encryption.
- **Audit log:** with `[log] access_log = true`, each HTTP request (RESP `KT.*` commands included) is logged at `info` with target `kivy_time::access`: method, path (never the query, which may hold a ticket), status, duration, token name (never the token), request id and trace id. Socket requests are logged with the op name and the peer's uid. There is no separate tamper-evident audit trail.
