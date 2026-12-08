#!/bin/sh
# Smoke test for a kivy-time image: health check, a write and read over the
# socket, HTTP on 0.0.0.0 with a token (401 without it), and a clean SIGTERM stop.
#   packaging/docker-smoke.sh <image>
set -eu
img=${1:?usage: $0 <image>}
name=kt-smoke-$$
dir=$(mktemp -d)
trap 'docker rm -f "$name" >/dev/null 2>&1 || true; rm -rf "$dir"' EXIT

# A token and its config, made by the image itself.
docker run --rm "$img" token create --name smoke --scopes admin > "$dir/out"
token=$(head -n1 "$dir/out")
sed -n '/^\[\[auth.tokens\]\]/,$p' "$dir/out" > "$dir/kivy-time.toml"
chmod a+r "$dir/kivy-time.toml"

docker run -d --name "$name" -p 127.0.0.1::7170 \
  -v "$dir/kivy-time.toml:/etc/kivy-time/kivy-time.toml:ro" \
  -e KIVY_TIME_HTTP_LISTEN=0.0.0.0:7170 "$img" >/dev/null

i=0
until [ "$(docker inspect -f '{{.State.Health.Status}}' "$name")" = healthy ]; do
  i=$((i + 1))
  if [ $i -gt 60 ] || [ "$(docker inspect -f '{{.State.Running}}' "$name")" != true ]; then
    docker logs "$name"; echo "FAIL: not healthy" >&2; exit 1
  fi
  sleep 2
done

docker exec "$name" kivy-time set smoke/a +1h --int 7 >/dev/null
docker exec "$name" kivy-time get smoke/a | grep -q 'smoke/a'

port=$(docker port "$name" 7170 | head -n1 | sed 's/.*://')
url="http://127.0.0.1:$port/v1/keys/smoke%2Fa"
code=$(curl -s -o /dev/null -w '%{http_code}' "$url")
[ "$code" = 401 ] || { echo "FAIL: no token gave $code, want 401" >&2; exit 1; }
curl -sf -H "authorization: Bearer $token" "$url" | grep -q '"value":7' \
  || { echo "FAIL: authed read" >&2; exit 1; }

# PID 1 must handle SIGTERM: stop well before Docker's 10 s SIGKILL.
start=$(date +%s)
docker stop "$name" >/dev/null
[ $(($(date +%s) - start)) -lt 8 ] || { echo "FAIL: slow stop (SIGTERM ignored?)" >&2; exit 1; }
[ "$(docker inspect -f '{{.State.ExitCode}}' "$name")" = 0 ] \
  || { docker logs "$name"; echo "FAIL: nonzero exit" >&2; exit 1; }
echo "ok: $img"
