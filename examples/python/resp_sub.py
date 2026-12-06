"""Redis protocol: a durable subscription read with LOOP.SUB.READ, then
acked. A minimal RESP client is inlined; with redis-py it is
`r.execute_command("LOOP.SUB.READ", "py-jobs", "CONSUMER", "c1", "BLOCK", 5000)`.

    LOOP_RESP=127.0.0.1:6380 LOOP_TOKEN=... python3 resp_sub.py
"""
import os
import socket

host, port = os.environ.get("LOOP_RESP", "127.0.0.1:6380").rsplit(":", 1)
conn = socket.create_connection((host, int(port)), timeout=15)
rd = conn.makefile("rb")


def reply():
    line = rd.readline().rstrip(b"\r\n")
    kind, rest = line[:1], line[1:]
    if kind in (b"+", b":"):
        return int(rest) if kind == b":" else rest.decode()
    if kind == b"-":
        raise RuntimeError(rest.decode())
    if kind == b"$":
        n = int(rest)
        return None if n < 0 else rd.read(n + 2)[:-2].decode()
    if kind == b"*":
        n = int(rest)
        return None if n < 0 else [reply() for _ in range(n)]
    raise RuntimeError(f"unexpected reply {line!r}")


def cmd(*args):
    out = [f"*{len(args)}\r\n".encode()]
    for a in args:
        b = str(a).encode()
        out.append(b"$%d\r\n%s\r\n" % (len(b), b))
    conn.sendall(b"".join(out))
    return reply()


def as_map(flat):
    """RESP2 maps are flat [k1, v1, k2, v2, ...] arrays."""
    return dict(zip(flat[::2], flat[1::2]))


if os.environ.get("LOOP_TOKEN"):
    cmd("AUTH", os.environ["LOOP_TOKEN"])
try:
    cmd("LOOP.SUB.DEL", "py-jobs")
except RuntimeError:
    pass
cmd("LOOP.SUB.CREATE", "py-jobs", "FILTER", "examples/resp/py/*")
print("set:", as_map(cmd("LOOP.SET", "examples/resp/py/job", "+200ms", "VALUE", "hello", "FIRE")))
items = as_map(cmd("LOOP.SUB.READ", "py-jobs", "CONSUMER", "c1", "COUNT", "1", "BLOCK", "5000"))["items"]
assert items, "no event within 5 s"
ev = as_map(items[0])
print("due:", ev["key"], ev["value"], "id", ev["id"])
print("acked:", cmd("LOOP.ACK", "py-jobs", ev["id"]))
