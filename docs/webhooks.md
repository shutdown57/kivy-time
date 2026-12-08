# Webhooks and hooks

Both deliver due events to something outside `kivy-time`. Each webhook endpoint and each hook is a durable subscription: `webhook/<name>` or `hook/<name>` (docs/events.md). So delivery:

- is at least once;
- only sends events whose write is durable;
- survives restarts (but an event in flight is delivered again after a restart, and its attempt count starts over at 1);
- retries on a schedule, and moves an event to the DLQ after the last attempt.

Inspect and manage these subscriptions like any other: `kivy-time subs info webhook/billing`, `GET /v1/subs/webhook%2Fbilling/dlq`, DLQ replay.

They are configured in the config file (docs/config.md), and changes need a restart:

- **Created at start**, delivering only events fired from then on.
- **Removed** when an endpoint or hook is gone from the config.
- **Started over** (from new events) when its filter or limits change.

## Webhooks

```toml
[[webhooks.endpoints]]
name = "billing"
url = "https://billing.example.com/kivy-time"
filter = "invoices/*"
secrets = ["whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw"]
```

Make a secret with `echo "whsec_$(openssl rand -base64 32)"`.

### Requests

Each event is one `POST` with a JSON body. `data` is the event, as in `/v1/watch`; `timestamp` is when it fired (`fired_at`). The send time is the `webhook-timestamp` header.

```json
{"type": "kivy-time.due", "timestamp": "2026-12-10T15:00:00.012Z",
 "data": {"id": "1-42-0", "key": "invoices/7", "time": "2026-12-10T15:00:00Z", "value": 7, "delivery_count": 1, ...}}
```

Headers follow [Standard Webhooks](https://github.com/standard-webhooks/standard-webhooks/blob/main/spec/standard-webhooks.md):

| Header | |
|---|---|
| `content-type` | `application/json` |
| `webhook-id` | The event id (`shard-rev-idx`). It stays the same on retries, so use it to drop duplicates. |
| `webhook-timestamp` | Unix seconds when this attempt was sent |
| `webhook-signature` | `v1,<base64 HMAC-SHA256>` of `{id}.{timestamp}.{body}`, one per secret, space-separated |
| `traceparent` | A new W3C trace context per attempt |
| `user-agent` | `kivy-time/<version>` |

**Rotating a secret:**

1. Add the new secret next to the old one. While both are configured, every request carries two signatures.
2. Give receivers the new secret.
3. Remove the old secret.

### Receivers

Verify with the official libraries. They also reject timestamps more than 5 minutes off, which protects against replays.

Python (`pip install standardwebhooks`):

```python
from standardwebhooks.webhooks import Webhook

wh = Webhook("whsec_...")

def handle(body: bytes, headers: dict) -> int:
    try:
        event = wh.verify(body, headers)  # raises on a bad signature or old timestamp
    except Exception:
        return 400
    # ... use event["data"], dropping duplicate headers["webhook-id"] ...
    return 204
```

Node (`npm install standardwebhooks`):

```js
import { Webhook } from "standardwebhooks";

const wh = new Webhook("whsec_...");

app.post("/kivy-time", express.raw({ type: "application/json" }), (req, res) => {
  try {
    const event = wh.verify(req.body, req.headers);
    // ... event.data ...
    res.sendStatus(204);
  } catch {
    res.sendStatus(400);
  }
});
```

Verify the raw body exactly as received, before parsing it.

Runnable receivers: [examples/python/webhook_receiver.py](../examples/python/webhook_receiver.py) and [examples/node/webhook_receiver.mjs](../examples/node/webhook_receiver.mjs) ([examples/README.md](../examples/README.md)).

### Responses and retries

| Response | Then |
|---|---|
| `2xx` | Done (acked) |
| `410 Gone` | The endpoint is stopped until restart, with an `error` log. Remove it from the config if it is gone for good, because its subscription keeps holding retained events. |
| `3xx` | A failure: redirects are not followed |
| Anything else, a timeout, or a connection error | Retried after the next step of `[webhooks] retry_schedule` (±20% jitter), or after `Retry-After` when the response has one |

- **`Retry-After`** is read in seconds or as an HTTP date, and capped at 1 day. It is ignored on a `3xx`.
- **Stuck attempts:** an event whose attempt never settles (the process is busy, a request hangs) is delivered again after `2 × timeout_ms + 60 s`.

- **Retry schedule:** by default 8 attempts: immediately, then after 5s, 5m, 30m, 2h, 5h, 10h and 10h.
- **After the last attempt:** the event goes to the DLQ, and `kivy-time` logs an `error` and counts `kivy_time_deliveries_total{outcome="dead"}`.
- **Limits:** response bodies are read up to `max_response_bytes`. Requests are limited per receiving host (`per_host_concurrency`) and per endpoint (`max_inflight`).

### SSRF protection

Unless `allow_private = true`, endpoints may not reach these addresses:

- loopback;
- private: RFC 1918 and `fc00::/7`;
- link-local: `169.254/16`, including cloud metadata, and `fe80::/10`;
- CGNAT `100.64/10`;
- `0.0.0.0/8`;
- `192.0.0.0/24` (protocol assignments) and `198.18.0.0/15` (benchmarking);
- multicast, `240.0.0.0/4` and broadcast, and the documentation ranges (`192.0.2/24`, `198.51.100/24`, `203.0.113/24`, `2001:db8::/32`);
- IPv6: unspecified, loopback, multicast, `fc00::/7`, `fe80::/10` and the old site-local `fec0::/10`;
- **every** IPv4-mapped (`::ffff:a.b.c.d`), IPv4-compatible (`::a.b.c.d`) and NAT64 (`64:ff9b::/96`, `64:ff9b:1::/48`) address, public or not: use the plain IPv4 address instead;
- 6to4 (`2002::/16`) addresses whose embedded IPv4 address is blocked.

How it is enforced:

- **IP-literal URLs** are refused when `kivy-time` starts.
- **Host names** are checked each time they are resolved, and the connection goes to exactly the checked addresses, so a DNS answer that changes afterwards (rebinding) can't redirect it. If any of a name's addresses is blocked, the name is refused.
- **Proxies** from the environment are ignored.
- **Redirects** are not followed.
- **Exceptions:** `allow_hosts` exempts hosts or IPs you trust, such as an internal receiver.

## Hooks

```toml
[[hooks]]
name = "notify"
filter = "alerts/*"
command = ["/usr/local/bin/notify", "--channel", "ops"]
timeout_secs = 10
max_concurrency = 2
```

Each event runs the command once. Defaults: `timeout_secs` 30, `max_concurrency` 1, `max_attempts` 5; each must be at least 1.

- **Shell:** none; `command` is the argv.
- **stdin:** the event JSON on one line (the same shape as `data` above).
- **Environment:** the server's, plus:

  | Variable | |
  |---|---|
  | `KIVY_TIME_HOOK` | The hook's name |
  | `KIVY_TIME_KEY` | The event's key |
  | `KIVY_TIME_EVENT_ID` | The event id (the same on retries) |
  | `KIVY_TIME_TIME` | The due time, RFC 3339 UTC |
  | `KIVY_TIME_TIME_NS` | The due time, nanoseconds since the epoch |
  | `KIVY_TIME_DELIVERY_COUNT` | The attempt number, starting at 1 |

- **stdout** is discarded. The end of **stderr** goes into the warning logged for a failed run.
- **Success:** exit status 0 acks the event.
- **Failure:** any other exit, or running past `timeout_secs`, is retried after 1s, 5s, 30s, then every 5m (each ±20% jitter), up to `max_attempts`; after that the event goes to the DLQ.
- **Stuck runs:** an event whose run never settles is delivered again after `timeout_secs + 60 s`.
- **Timeouts:** the hook runs in its own process group, and a timeout kills the whole group, including anything the command started.

**systemd:** `MemoryDenyWriteExecute=yes` stops JIT runtimes (Node, Java, LuaJIT, PyPy) from running as hooks. Turn it off in a drop-in when a hook needs one:

```ini
# /etc/systemd/system/kivy-time.service.d/hooks.conf
[Service]
MemoryDenyWriteExecute=no
```
