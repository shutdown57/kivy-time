#!/usr/bin/env bash
# Power-loss tests with LazyFS, in a Docker container (FUSE needs /dev/fuse
# and SYS_ADMIN inside the container; no VM).
#   tests/chaos/lazyfs.sh [path/to/kivy-time]      LAZYFS_RUNS=5 per case
set -euo pipefail
KT=$(realpath "${1:-target/release/kivy-time}")
here=$(cd "$(dirname "$0")/lazyfs" && pwd)
docker build -q -t kivy-time-lazyfs "$here" > /dev/null
docker run --rm --device /dev/fuse --cap-add SYS_ADMIN --security-opt apparmor:unconfined \
  -e LAZYFS_RUNS -v "$KT:/kivy-time:ro" -v "$here:/c:ro" kivy-time-lazyfs bash /c/inside.sh
