#!/usr/bin/env bash
# update.sh — rebuild and upgrade an existing installation through the native
# package, so the package database stays accurate and local files are kept.
#
# Usage:
#   ./dist/update.sh
#   sudo ./dist/update.sh

set -euo pipefail

installer="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/install.sh"
if [[ "$EUID" -eq 0 ]]; then
    exec "$installer" --update
fi
exec sudo "$installer" --update
