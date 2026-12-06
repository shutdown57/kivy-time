#!/usr/bin/env bash
# The `loop` CLI against a running server (socket from LOOP_SOCKET or the
# config, token from LOOP_TOKEN).
set -euo pipefail
loop set examples/shell/cli +1s --value hello
loop get examples/shell/cli
loop watch examples/shell/cli --count 1 -o jsonl # waits for the due event
loop keys examples/shell/
