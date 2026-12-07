#!/usr/bin/env bash
# Power-loss tests with LazyFS, in a Docker container (FUSE needs /dev/fuse
# and SYS_ADMIN inside the container; no VM).
#   tests/chaos/lazyfs.sh [path/to/loop]      LAZYFS_RUNS=5 per case
set -euo pipefail
LOOP=$(realpath "${1:-target/release/loop}")
here=$(cd "$(dirname "$0")/lazyfs" && pwd)
docker build -q -t loop-lazyfs "$here" > /dev/null
docker run --rm --device /dev/fuse --cap-add SYS_ADMIN --security-opt apparmor:unconfined \
  -e LAZYFS_RUNS -v "$LOOP:/loop:ro" -v "$here:/c:ro" loop-lazyfs bash /c/inside.sh
