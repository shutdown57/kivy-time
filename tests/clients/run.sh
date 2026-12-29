#!/usr/bin/env bash
# Redis client libraries against the RESP frontend, each in its language's
# official container image (Docker, --network host): redis-py, ioredis,
# go-redis v9, Jedis, redis-rs. Each connects with its default handshake
# (HELLO 3 + CLIENT SETINFO where the library sends them), writes with
# KT.SET and reads back with GET.
#   tests/clients/run.sh [path/to/kivy-time] [client...]
set -euo pipefail
KT=$(realpath "${1:-$(dirname "$0")/../../target/release/kivy-time}"); shift || true
cd "$(dirname "$0")"
CLIENTS=("${@:-redis-py ioredis go-redis jedis redis-rs}")
read -ra CLIENTS <<< "${CLIENTS[*]}"
T=$(mktemp -d)
PORT=$(python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1])')
"$KT" serve --set "server.data_dir=\"$T/data\"" --set "unix.path=\"$T/s.sock\"" \
  --set 'http.listen=""' --set "resp.listen=\"127.0.0.1:$PORT\"" \
  --set storage.shards=2 --set storage.wal_segment_bytes=1048576 > "$T/log" 2>&1 &
SERVER=$!
trap 'kill $SERVER 2>/dev/null; wait $SERVER 2>/dev/null; rm -rf "$T"' EXIT
for _ in $(seq 100); do grep -q 'kivy-time is ready' "$T/log" && break; sleep 0.1; done
export KIVY_TIME_RESP=127.0.0.1:$PORT
d=(docker run --rm --network host -e KIVY_TIME_RESP -v "$PWD:/c:ro" -w /c)
failed=0
for c in "${CLIENTS[@]}"; do
  case $c in
    redis-py) cmd=("${d[@]}" python:3.14-slim sh -c 'pip install -q --root-user-action=ignore redis && python redis_py.py') ;;
    ioredis) cmd=("${d[@]}" node:26-slim sh -c 'cd /tmp && npm i -s ioredis@5 >/dev/null && cp /c/ioredis.mjs . && node ioredis.mjs') ;;
    go-redis) cmd=("${d[@]}" golang:1.26 sh -c 'cp -r /c/go /tmp/g && cd /tmp/g && go mod tidy >/dev/null 2>&1 && go run .') ;;
    # Plugin and version spelled out: resolving the bare `dependency:` prefix
    # needs an extra metadata lookup, which failed whenever Maven Central stalled.
    jedis) cmd=("${d[@]}" maven:3-eclipse-temurin-25 sh -c 'cp /c/jedis/pom.xml /tmp && cd /tmp && for i in 1 2 3; do mvn -q -B org.apache.maven.plugins:maven-dependency-plugin:3.11.0:copy-dependencies -DoutputDirectory=lib -DincludeScope=runtime && break; [ $i = 3 ] && exit 1; sleep $((i * 10)); done; java -cp "lib/*" /c/jedis/Main.java') ;;
    redis-rs) cmd=("${d[@]}" rust:1 sh -c 'cp -r /c/rs /tmp/rs && cd /tmp/rs && cargo run -q') ;;
    *) echo "unknown client $c"; exit 2 ;;
  esac
  if "${cmd[@]}"; then :; else echo "FAIL: $c"; failed=1; fi
done
exit $failed
