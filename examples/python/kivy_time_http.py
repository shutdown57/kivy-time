"""A tiny HTTP helper shared by the Python examples (standard library only;
httpx or requests work the same way)."""
import json
import os
import urllib.parse
import urllib.request

BASE = os.environ.get("KIVY_TIME_HTTP", "http://127.0.0.1:7170")
TOKEN = os.environ.get("KIVY_TIME_TOKEN")


def headers(extra=None):
    h = {"content-type": "application/json"}
    if TOKEN:
        h["authorization"] = f"Bearer {TOKEN}"
    return {**h, **(extra or {})}


def key_path(key):
    """Keys may contain '/': escape them in the URL path."""
    return "/v1/keys/" + urllib.parse.quote(key, safe="")


def call(method, path, body=None, extra_headers=None):
    """Returns (status, headers, JSON body)."""
    data = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(BASE + path, data=data, method=method, headers=headers(extra_headers))
    with urllib.request.urlopen(req, timeout=10) as r:
        raw = r.read()
        return r.status, {k.lower(): v for k, v in r.headers.items()}, json.loads(raw) if raw else None
