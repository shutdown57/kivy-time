#!/usr/bin/env bash
# Runs every example against a fresh server (with a token, HTTP, RESP and
# two webhook endpoints). Examples whose runtime is missing are skipped.
#
#   examples/run.sh            # all
#   examples/run.sh python     # only names containing "python"
set -euo pipefail
cd "$(dirname "$0")/.."
only="${1:-}"

cargo build -q -p kivy-time-cli -p kivy-time-client --examples --bins
KT="$PWD/target/debug/kivy-time"
T="$(mktemp -d)"
port() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
HTTP_PORT=$(port) RESP_PORT=$(port) PY_HOOK=$(port) NODE_HOOK=$(port)
SECRET="whsec_$(head -c 32 /dev/urandom | base64)"

"$KT" token create --name examples --scopes admin > "$T/token"
export KIVY_TIME_TOKEN="$(head -1 "$T/token")"
export KIVY_TIME_HTTP="http://127.0.0.1:$HTTP_PORT" KIVY_TIME_RESP="127.0.0.1:$RESP_PORT"
export KIVY_TIME_SOCKET="$T/kivy-time.sock" KIVY_TIME_WEBHOOK_SECRET="$SECRET"
export KIVY_TIME_PY_HOOK_PORT=$PY_HOOK KIVY_TIME_NODE_HOOK_PORT=$NODE_HOOK
cat > "$T/kivy-time.toml" <<TOML
[server]
data_dir = "$T/data"
# Small: the defaults preallocate 64 MiB of WAL per shard.
[storage]
shards = 2
wal_segment_bytes = 1048576
[unix]
path = "$T/kivy-time.sock"
[http]
listen = "127.0.0.1:$HTTP_PORT"
[resp]
listen = "127.0.0.1:$RESP_PORT"
[webhooks]
allow_hosts = ["127.0.0.1"]
retry_schedule = ["0s", "1s", "1s", "1s", "1s"]
[[webhooks.endpoints]]
name = "python"
url = "http://127.0.0.1:$PY_HOOK/hook"
filter = "examples/webhook/python"
secrets = ["$SECRET"]
[[webhooks.endpoints]]
name = "node"
url = "http://127.0.0.1:$NODE_HOOK/hook"
filter = "examples/webhook/node"
secrets = ["$SECRET"]
$(tail -n +2 "$T/token")
TOML

HOME="$T" "$KT" serve -c "$T/kivy-time.toml" > "$T/server.log" 2>&1 &
SERVER=$!
trap 'kill $SERVER 2>/dev/null; wait $SERVER 2>/dev/null; rm -rf -- "${T:?}"' EXIT
for _ in $(seq 100); do curl -sf "$KIVY_TIME_HTTP/ready" > /dev/null && break; sleep 0.1; done

pass=0 fail=0 skip=0
run() { # name, needed command, command...
  local name=$1 need=$2; shift 2
  [[ -n "$only" && "$name" != *"$only"* ]] && return
  if ! command -v "$need" > /dev/null; then
    echo "SKIP $name ($need not installed)"; skip=$((skip + 1)); return
  fi
  if out=$(timeout 30 "$@" 2>&1); then
    echo "ok   $name"; pass=$((pass + 1))
  else
    echo "FAIL $name"; echo "$out" | sed 's/^/     /'; fail=$((fail + 1))
  fi
}
export PATH="$PWD/target/debug:$PATH"
# The binaries built above: `cargo run -p` alone resolves other features and
# would rebuild inside the 30 s timeout.
run rust/embedded cargo  target/debug/examples/embedded
run rust/client   cargo  target/debug/examples/client
run python/http_sse python3 python3 -I examples/python/http_sse.py
run python/resp     python3 python3 -I examples/python/resp_sub.py
run python/webhook  python3 python3 -I examples/python/webhook_receiver.py
run node/http_ws    node node examples/node/http_ws.mjs
run node/resp       node node examples/node/resp.mjs
run node/webhook    node node examples/node/webhook_receiver.mjs
run shell/curl      curl bash examples/shell/curl.sh
run shell/cli       kivy-time bash examples/shell/cli.sh
run shell/redis-cli redis-cli bash examples/shell/redis-cli.sh
echo "$pass passed, $fail failed, $skip skipped"
if [[ $fail -gt 0 ]]; then echo "--- server log"; tail -20 "$T/server.log"; exit 1; fi
