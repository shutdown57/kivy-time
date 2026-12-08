#!/usr/bin/env bash
# Runs in the container: for each case, write through LazyFS, SIGKILL the
# server, drop every unsynced byte ("power loss"), restart and check.
#   group: every acknowledged write is there
#   async: recovery is clean and holds a contiguous prefix of the writes
set -euo pipefail
KT=/kivy-time; RUNS=${LAZYFS_RUNS:-5}
M=/tmp/lfs.mnt R=/tmp/lfs.root
mkdir -p $M $R
cd /opt/lazyfs/lazyfs
./scripts/mount-lazyfs.sh -c /c/config.toml -m $M -r $R > /tmp/mount.log 2>&1
for _ in $(seq 100); do [[ -p /tmp/faults.fifo ]] && mountpoint -q $M && break; sleep 0.1; done
mountpoint -q $M || { cat /tmp/mount.log; exit 1; }
# Self-check: the fault really drops unsynced data, and only that.
python3 -c "
import os
f = os.open('$M/synced', os.O_WRONLY | os.O_CREAT, 0o600); os.write(f, b'x' * 4096); os.fsync(f); os.close(f)
d = os.open('$M', os.O_RDONLY); os.fsync(d); os.close(d)
f = os.open('$M/unsynced', os.O_WRONLY | os.O_CREAT, 0o600); os.write(f, b'y' * 4096); os.close(f)
"
echo "lazyfs::clear-cache" > /tmp/faults.fifo; sleep 0.3
[[ $(stat -c %s $M/synced) -eq 4096 ]] || { echo "self-check: fsynced data lost"; exit 1; }
[[ ! -s $M/unsynced ]] || { echo "self-check: clear-cache kept unsynced data"; exit 1; }
rm -f $M/synced $M/unsynced
echo "self-check ok: clear-cache drops unsynced data and keeps fsynced data"

export KIVY_TIME_SOCKET=/tmp/s.sock
serve() { # data dir, extra --set args...
  local d=$1; shift
  $KT serve --set "server.data_dir=\"$d\"" --set 'unix.path="/tmp/s.sock"' --set 'http.listen=""' \
    --set storage.shards=2 --set storage.wal_segment_bytes=1048576 "$@" > /tmp/server.log 2>&1 &
  SERVER=$!
  for _ in $(seq 200); do $KT health > /dev/null 2>&1 && return; kill -0 $SERVER 2>/dev/null || break; sleep 0.05; done
  echo "server did not start"; tail -5 /tmp/server.log; exit 1
}
fail=0
for case in "memory group" "memory async" "vlog group" "vlog async" "fjall group" "fjall async"; do
  read -r engine mode <<< "$case"
  args=(--set "durability.default=\"$mode\"")
  value=v; [[ $engine == vlog ]] && value=$(head -c 5000 /dev/zero | tr '\0' v)  # past vlog_threshold_bytes
  [[ $engine == fjall ]] && args+=(--set 'storage.engine="fjall"')
  for run in $(seq "$RUNS"); do
    d=$M/$engine-$mode-$run
    serve "$d" "${args[@]}"
    acked=0
    end=$((SECONDS + 1 + RANDOM % 3))
    while (( SECONDS < end )); do
      i=$((acked + 1))
      $KT set "k/$(printf %06d $i)" +1h --value "$value-$i" > /dev/null 2>&1 || break
      acked=$i
    done
    kill -9 $SERVER; wait $SERVER 2>/dev/null || true
    echo "lazyfs::clear-cache" > /tmp/faults.fifo; sleep 0.3
    serve "$d" "${args[@]}"
    $KT keys k/ --limit 1000000 > /tmp/keys
    found=$(grep -c . /tmp/keys || true)
    last=$(sort /tmp/keys | tail -1 | tr -dc 0-9 | sed 's/^0*//')
    kill $SERVER; wait $SERVER 2>/dev/null || true
    status=ok
    if [[ $mode == group && $found -lt $acked ]]; then status="FAIL (lost acknowledged writes)"; fail=1; fi
    if [[ $found -gt 0 && ${last:-0} -ne $found ]]; then status="FAIL (not a prefix: $found keys, last k/$last)"; fail=1; fi
    # async may lose the last max_unflushed_age_ms (100 ms); one CLI write
    # takes over 0.5 ms here, so that is at most 200 writes.
    if [[ $mode == async ]] && (( acked - found > 200 )); then status="FAIL (async lost $((acked - found)), over the 100 ms window)"; fail=1; fi
    if (( found > acked + 1 )); then status="FAIL (more keys than writes)"; fail=1; fi
    printf '%-7s %-6s run %d: acked %4d, after power loss %4d  %s\n' "$engine" "$mode" "$run" "$acked" "$found" "$status"
  done
done
cd /opt/lazyfs/lazyfs && ./scripts/umount-lazyfs.sh -m $M > /dev/null 2>&1 || fusermount3 -uz $M
exit $fail
