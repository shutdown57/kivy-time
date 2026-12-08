#!/usr/bin/env bash
# The `kivy-time` CLI against a running server (socket from KIVY_TIME_SOCKET or the
# config, token from KIVY_TIME_TOKEN).
set -euo pipefail
kivy-time set examples/shell/cli +1s --value hello
kivy-time get examples/shell/cli
kivy-time watch examples/shell/cli --count 1 -o jsonl # waits for the due event
kivy-time keys examples/shell/
