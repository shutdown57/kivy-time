# Examples

Each example schedules something a few hundred milliseconds ahead, then
receives it when it is due. Each one checks its own result and exits
non-zero on failure. They need no packages beyond the language runtime.

| Example | Shows |
|---|---|
| `rust/embedded.rs` | `loop` inside your process (`Db`), no server |
| `rust/client.rs` | `loop-client` over the Unix socket: `write_retry`, a `Resume` watch that survives restarts |
| `python/http_sse.py` | HTTP writes with `Idempotency-Key`, reads, the SSE stream |
| `python/resp_sub.py` | Redis protocol: `LOOP.SUB.CREATE`, `LOOP.SUB.READ`, `LOOP.ACK` |
| `python/webhook_receiver.py` | A webhook receiver checking Standard Webhooks signatures |
| `python/loop_http.py` | Not an example: the small HTTP helper (`call`, `headers`, `key_path`) the Python examples import |
| `node/http_ws.mjs` | `fetch`, then a WebSocket opened with a ticket (the browser pattern) |
| `node/resp.mjs` | Redis protocol from Node |
| `node/webhook_receiver.mjs` | A webhook receiver in Node |
| `shell/curl.sh`, `shell/cli.sh`, `shell/redis-cli.sh` | curl, the `loop` CLI, redis-cli |

The Python and Node examples inline what a library would do: a few lines of
RESP, Standard Webhooks verification. With packages it gets shorter:

- Python: `httpx`, `redis-py` (`r.execute_command("LOOP.SUB.READ", ...)`), `standardwebhooks`.
- Node: `ioredis` (`redis.call("LOOP.SUB.READ", ...)`), `standardwebhooks`.

## Running them

`examples/run.sh` starts a fresh server with a token, HTTP, RESP and two
webhook endpoints, then runs every example against it. It skips examples
whose runtime is missing, and CI runs it on every push.

```sh
examples/run.sh          # all of them
examples/run.sh node     # names containing "node"
```

To run one against your own server, set the variables it reads:
`LOOP_HTTP` (`http://127.0.0.1:7170`), `LOOP_RESP` (`127.0.0.1:6380`),
`LOOP_SOCKET`, `LOOP_TOKEN`, and for the receivers `LOOP_WEBHOOK_SECRET`
and `LOOP_PY_HOOK_PORT` / `LOOP_NODE_HOOK_PORT`.
