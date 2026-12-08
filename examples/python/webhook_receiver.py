"""A webhook receiver that checks Standard Webhooks signatures (what the
`standardwebhooks` package does, inlined). It schedules an event for
itself, then exits once it has received and verified it.

Server config:
    [[webhooks.endpoints]]
    name = "python"
    url = "http://127.0.0.1:8001/hook"
    filter = "examples/webhook/python"
    secrets = ["whsec_..."]
"""
import base64
import hashlib
import hmac
import json
import os
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from kivy_time_http import call, key_path  # noqa: E402

SECRET = base64.b64decode(os.environ["KIVY_TIME_WEBHOOK_SECRET"].removeprefix("whsec_"))
PORT = int(os.environ.get("KIVY_TIME_PY_HOOK_PORT", "8001"))
KEY = "examples/webhook/python"
seen = set()
done = threading.Event()


def verify(headers, body):
    msg_id, ts = headers["webhook-id"], headers["webhook-timestamp"]
    if abs(time.time() - int(ts)) > 300:
        raise ValueError("timestamp too old or in the future")
    mac = hmac.new(SECRET, f"{msg_id}.{ts}.".encode() + body, hashlib.sha256).digest()
    want = base64.b64encode(mac).decode()
    # One "v1,<sig>" per configured secret (rotation), space-separated.
    if not any(hmac.compare_digest(want, s.removeprefix("v1,")) for s in headers["webhook-signature"].split()):
        raise ValueError("bad signature")
    return json.loads(body)


class Hook(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers["content-length"]))
        try:
            event = verify(self.headers, body)
        except (KeyError, ValueError) as e:
            self.send_response(401)
            self.end_headers()
            print("rejected:", e)
            return
        self.send_response(204)  # any 2xx acks; anything else is retried
        self.end_headers()
        if self.headers["webhook-id"] in seen:  # at-least-once: drop duplicates
            return
        seen.add(self.headers["webhook-id"])
        print("verified:", event["type"], event["data"]["key"], event["data"]["value"])
        if event["data"]["key"] == KEY:
            done.set()

    def log_message(self, *_):
        pass


server = HTTPServer(("127.0.0.1", PORT), Hook)
threading.Thread(target=server.serve_forever, daemon=True).start()
call("PUT", key_path(KEY), {"time": "+200ms", "value": "invoice 7", "fire": True})
assert done.wait(15), "no verified webhook within 15 s"
server.shutdown()
