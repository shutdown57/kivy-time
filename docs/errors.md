# Error codes

Every error `kivy-time` returns carries one of these codes, on every surface:

- **HTTP:** the `code` field of the `application/problem+json` body ([http.md](http.md#status-codes)).
- **Unix socket:** the `u16` in an `Error` frame ([protocol.md](protocol.md#errors-and-closing)).
- **RESP:** the error line's prefix ([resp.md](resp.md#errors)).
- **CLI:** the process exit code ([cli.md](cli.md#exit-codes)).

Code: `kivy_time_proto::Code`. A code a client doesn't know decodes as `INTERNAL`.

| Code | Wire | HTTP | RESP | CLI exit | Meaning | What to do |
|---|---|---|---|---|---|---|
| `NOT_FOUND` | 1 | 404 | `-NOTFOUND` | 3 | No such key, entry, subscription or route | Check the name. Deleting something already gone is `NOT_FOUND`, so treat it as done if that's what you wanted |
| `CONFLICT` | 2 | 409, or 412 for `If-Match` / `If-None-Match` | `-CONFLICT` | 4 | A condition failed: a `mod_rev` didn't match, the key exists (create only), append to a single key, a subscription exists with another config, an `Idempotency-Key` is still in use | Read the key again and retry with its new `mod_rev`, or pick another name. For idempotency, wait and retry |
| `INVALID_ARGUMENT` | 3 | 400 (405 for a wrong method) | `-ERR` | 2 | The request can't be read: bad JSON, time, key, cursor, option or frame | Fix the request; retrying it unchanged fails again |
| `UNPROCESSABLE` | 4 | 422 | `-ERR` | 2 | Read, but can't be done: transaction keys in different shards, an `Idempotency-Key` reused with another body, no common protocol version | Put the keys under one `{tag}`; use a new idempotency key; upgrade the client |
| `UNSUPPORTED_MEDIA` | 5 | 415 | `-ERR` | 2 | A body that isn't `application/json` | Send `Content-Type: application/json` |
| `TOO_LARGE` | 6 | 413 | `-TOOLARGE` | 2 | Over a limit: body, frame, key, value, ops per transaction or batch | Split the request, or raise the `[limits]` / `[http]` / `[unix]` setting |
| `UNAUTHENTICATED` | 7 | 401 | `-NOAUTH` | 5 | No token where one is needed | Send `Authorization: Bearer …`, or `AUTH` on RESP |
| `WRONG_CREDENTIALS` | 8 | 401 | `-WRONGPASS` | 5 | Unknown token, or a used or expired ticket | Check the token against `[[auth.tokens]]`; get a new ticket |
| `FORBIDDEN` | 9 | 403 | `-NOPERM` | 5 | The token lacks the scope for this key or route; a Unix peer not in `peer_uids` / `peer_gid` | Use a token with the scope, or add the scope ([security.md](security.md)) |
| `RATE_LIMITED` | 10 | 429 | `-ERR rate limited:` | 6 | Over the token's `rate_per_sec` / `burst` | Retry after `Retry-After` seconds |
| `OVERLOADED` | 11 | 503 | `-OVERLOADED` | 6 | Too many requests, streams or connections, or over `limits.memory_budget_bytes` | Retry with backoff (`Retry-After` when given); raise the cap if it is routine |
| `UNAVAILABLE` | 12 | 503 | `-LOADING` | 6 | Shutting down, or a shard is closed or failed an fsync, snapshot or backup | Retry against the restarted server; check the logs when it isn't shutting down |
| `TIMEOUT` | 13 | 504 | `-ERR timeout:` | 7 | Over `[http] request_timeout_ms`, or a socket idle past `[unix] idle_timeout_secs` | Retry; a write may still have been applied, so read before writing again or use an `Idempotency-Key` |
| `INTERNAL` | 14 | 500 | `-ERR internal:` | 1 | A bug or an I/O failure on the server | Check the server log for the `request_id`; report it ([SECURITY.md](../SECURITY.md) for security issues) |

- **Retryable:** `RATE_LIMITED`, `OVERLOADED`, `UNAVAILABLE` and `TIMEOUT` (exit codes 6 and 7). The others fail again unless the request or the data changes.
- **CLI exit codes:** 0 is success. Local errors use the same numbers: bad input (a flag, a time, a cron expression, the config) is 2, a missing key is 3, and anything else (such as a refused connection) is 1.
