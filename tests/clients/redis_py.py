# redis-py, RESP3 (sends HELLO 3 and CLIENT SETINFO on connect).
import os, redis
host, port = os.environ["KIVY_TIME_RESP"].rsplit(":", 1)
r = redis.Redis(host=host, port=int(port), protocol=3, decode_responses=True)
assert r.ping()
r.execute_command("KT.SET", "clients/redis-py", "+1h", "VALUE", "py")
t = r.get("clients/redis-py")
assert t and t[:2] == "20", t
print("redis-py ok", t)
