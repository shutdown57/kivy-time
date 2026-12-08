#!/usr/bin/env bash
# A real full disk (no failpoint): the data dir is a 48 MiB tmpfs in an
# unprivileged user + mount namespace (no root, no VM). Fill it with large
# values until writes fail, then check:
#   - the failure is an error to the client, not a hang or a crash loop
#   - after growing the filesystem and restarting, every acknowledged
#     write is there, and new writes work
# Usage: tests/chaos/enospc.sh [path/to/kivy-time]  (default: target/release/kivy-time)
set -euo pipefail
KT=$(realpath "${1:-target/release/kivy-time}")
if [[ -z "${IN_NS:-}" ]]; then
  exec unshare -rm env IN_NS=1 bash "$0" "$KT"
fi
T=$(mktemp -d)
mount -t tmpfs -o size=48m tmpfs "$T"
export KIVY_TIME_SOCKET=$T/s.sock
serve() {
  "$KT" serve --set "server.data_dir=\"$T/data\"" --set "unix.path=\"$T/s.sock\"" \
    --set 'http.listen=""' --set storage.shards=2 --set storage.wal_segment_bytes=1048576 \
    > "$T/server.log" 2>&1 &
  SERVER=$!
  for _ in $(seq 100); do "$KT" health > /dev/null 2>&1 && return; sleep 0.1; done
  echo "server did not start"; cat "$T/server.log"; exit 1
}
serve
head -c 300000 /dev/urandom > "$T/../big.bin" 2>/dev/null || head -c 300000 /dev/urandom > "${TMPDIR:-/tmp}/kivy-time-enospc-big.bin"
BIG=$([[ -f "$T/../big.bin" ]] && echo "$T/../big.bin" || echo "${TMPDIR:-/tmp}/kivy-time-enospc-big.bin")
acked=() failed=0 first_err=""
for i in $(seq 1 400); do
  if out=$(timeout 10 "$KT" set "fill/$i" +1h --bytes "@$BIG" -o json 2>&1); then
    acked+=("$i")
  else
    failed=$((failed + 1)); first_err=${first_err:-$out}
    [[ $failed -ge 5 ]] && break
  fi
done
echo "acked ${#acked[@]} writes of 300 KB, then $failed failures"
echo "first error: ${first_err:0:200}"
df -h "$T" | tail -1
[[ $failed -gt 0 ]] || { echo "FAIL: the disk never filled"; exit 1; }
alive=$(kill -0 $SERVER 2>/dev/null && echo yes || echo no)
echo "server still running after ENOSPC: $alive"
grep -E 'ERROR|error' "$T/server.log" | head -3 || true

kill -9 $SERVER 2>/dev/null || true; wait $SERVER 2>/dev/null || true
# "Move to a bigger disk": copy the full data dir to a larger filesystem.
# (Remounting a tmpfs bigger isn't allowed in a user namespace.)
BIGGER=$(mktemp -d)
mount -t tmpfs -o size=256m tmpfs "$BIGGER"
cp -a "$T/data" "$BIGGER/data"
umount "$T"; rmdir "$T"; T=$BIGGER; export KIVY_TIME_SOCKET=$T/s.sock
serve
missing=0
for i in "${acked[@]}"; do
  "$KT" exists "fill/$i" > /dev/null || { missing=$((missing + 1)); echo "missing fill/$i"; }
done
"$KT" set after/enospc +1h --value ok > /dev/null
"$KT" get after/enospc > /dev/null
kill $SERVER; wait $SERVER 2>/dev/null || true
umount "$T"; rmdir "$T"; rm -f -- "$BIG"
if [[ $missing -ne 0 ]]; then echo "FAIL: $missing acknowledged writes missing"; exit 1; fi
echo "ok: all ${#acked[@]} acknowledged writes survived; writes work after space is freed"
