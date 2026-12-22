#!/usr/bin/env bash
# Two-agent pairing, transfer and disconnect scenario. It runs on temporary
# directories with simulated devices and never touches a running agent.
set -euo pipefail
cd "$(dirname "$0")"

isolated=$(mktemp -d)
trap 'rm -rf "$isolated"' EXIT

env -u WAYLAND_DISPLAY -u DISPLAY -u DBUS_SESSION_BUS_ADDRESS \
    XDG_CONFIG_HOME="$isolated/config" XDG_CACHE_HOME="$isolated/cache" XDG_RUNTIME_DIR="$isolated/run" \
    timeout 600 cargo test -p manguesechee-agent integration_tests -- --nocapture
