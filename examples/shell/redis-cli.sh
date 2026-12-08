#!/usr/bin/env bash
# redis-cli against the RESP frontend: a write, then a durable
# subscription read and ack.
#
#   KIVY_TIME_RESP=127.0.0.1:6380 KIVY_TIME_TOKEN=... bash redis-cli.sh
set -euo pipefail
resp=${KIVY_TIME_RESP:-127.0.0.1:6380}
r=(redis-cli --raw -h "${resp%:*}" -p "${resp##*:}")
[[ -n "${KIVY_TIME_TOKEN:-}" ]] && r+=(--no-auth-warning -a "$KIVY_TIME_TOKEN")

"${r[@]}" KT.SUB.DEL sh-jobs > /dev/null || true
"${r[@]}" KT.SUB.CREATE sh-jobs FILTER 'examples/resp/sh/*'
"${r[@]}" KT.SET examples/resp/sh/job +200ms VALUE hello FIRE
out=$("${r[@]}" KT.SUB.READ sh-jobs CONSUMER c1 COUNT 1 BLOCK 5000)
echo "$out"
# --raw prints the reply flat; the event id follows the "id" field.
id=$(echo "$out" | grep -A1 -x id | tail -1)
[[ -n "$id" ]] || { echo "no event within 5 s" >&2; exit 1; }
"${r[@]}" KT.ACK sh-jobs "$id"
