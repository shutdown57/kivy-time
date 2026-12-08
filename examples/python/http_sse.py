"""HTTP API: a batch made safe to retry with an Idempotency-Key, a read,
and the due event from the SSE stream.

    KIVY_TIME_HTTP=http://127.0.0.1:7170 KIVY_TIME_TOKEN=... python3 http_sse.py
"""
import json
import os
import sys
import urllib.request
import uuid

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from kivy_time_http import BASE, call, headers, key_path  # noqa: E402

KEY = "examples/python/report"

# Open the stream first, so the event can't be missed.
stream = urllib.request.urlopen(
    urllib.request.Request(BASE + "/v1/watch?filter=examples/python/*", headers=headers()), timeout=15
)

# Retrying with the same Idempotency-Key (on /v1/batch and /v1/txn)
# replays the first response instead of writing twice.
body = {"ops": [{"op": "set", "key": KEY, "time": "+300ms", "value": {"to": "ops"}, "fire": True}]}
idem = {"Idempotency-Key": str(uuid.uuid4())}
_, _, first = call("POST", "/v1/batch", body, idem)
_, h, again = call("POST", "/v1/batch", body, idem)
assert again == first and h.get("idempotent-replayed") == "true", (first, again, h)
print("written:", first["results"][0])

_, _, got = call("GET", key_path(KEY))
print("pending:", got["latest"]["state"], got["latest"]["time"])

event = {}
for raw in stream:  # SSE: "event: due", "id: <cursor>", "data: {...}", ""
    line = raw.decode().rstrip("\n")
    if line.startswith("event:"):
        event["type"] = line[6:].strip()
    elif line.startswith("id:"):
        event["id"] = line[3:].strip()
    elif line.startswith("data:"):
        event["data"] = json.loads(line[5:])
    elif line == "" and event.get("type") == "due":
        break
print("due:", event["data"]["key"], event["data"]["value"], "resume with Last-Event-ID:", event["id"])
assert event["data"]["key"] == KEY
