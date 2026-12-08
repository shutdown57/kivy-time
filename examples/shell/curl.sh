#!/usr/bin/env bash
# HTTP API with curl: a write, a read, and the due event from the SSE stream.
#
#   KIVY_TIME_HTTP=http://127.0.0.1:7170 KIVY_TIME_TOKEN=... bash curl.sh
set -euo pipefail
base=${KIVY_TIME_HTTP:-http://127.0.0.1:7170}
auth=()
[[ -n "${KIVY_TIME_TOKEN:-}" ]] && auth=(-H "Authorization: Bearer $KIVY_TIME_TOKEN")
key=examples%2Fshell%2Fcurl # keys with '/' are escaped in the path

# Watch first (-N: no buffering), so the event can't be missed.
events=$(mktemp)
curl -sN "${auth[@]}" "$base/v1/watch?filter=examples/shell/*" > "$events" &
watcher=$!
trap 'kill $watcher 2>/dev/null; rm -f -- "$events"' EXIT
sleep 0.2

curl -sf "${auth[@]}" -X PUT -H 'content-type: application/json' \
  -d '{"time": "+300ms", "value": {"to": "ops"}, "fire": true}' "$base/v1/keys/$key"
echo
curl -sf "${auth[@]}" "$base/v1/keys/$key"
echo

for _ in $(seq 100); do
  if grep -q '^event: due' "$events"; then
    grep -m1 '^data:' "$events"
    exit 0
  fi
  sleep 0.1
done
echo "no event within 10 s" >&2
exit 1
