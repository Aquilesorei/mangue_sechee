#!/usr/bin/env bash
# install.sh — package and install Manguesechee on the current machine.
#
# Usage:
#   sudo ./dist/install.sh          # auto-detect format
#   sudo ./dist/install.sh --deb    # force .deb
#   sudo ./dist/install.sh --rpm    # force .rpm

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="$REPO_ROOT/dist"

source "$DIST_DIR/platform.sh"

FORMAT=auto
mode=auto
for arg in "$@"; do
  case "$arg" in
    auto|deb|rpm|--deb|--rpm) FORMAT="${arg#--}" ;;
    --update) mode=update ;;
    --force) mode=install ;;
    *) echo "Usage: $0 [--deb|--rpm] [--update|--force]" >&2; exit 1 ;;
  esac
done
if [[ "$FORMAT" == auto ]]; then
  FORMAT=$(package_format)
fi

# APT also handles upgrades of locally built packages.
if [[ "$FORMAT" == rpm && "$mode" == update ]]; then
  exec "$DIST_DIR/update.sh"
fi

# ── Check we're running as root (needed for package install) ──────────────────

if [[ "$EUID" -ne 0 ]]; then
  echo "error: install.sh must be run with sudo for initial system installation."
  echo "  sudo ./dist/install.sh"
  exit 1
fi

# ── Ensure build tools are present ───────────────────────────────────────────

check_tool() {
  command -v "$1" &>/dev/null && return 0
  echo "==> Installing build prerequisite: $2"
  case "$FORMAT" in
    deb) apt-get install -y "$2" ;;
    rpm) dnf install -y "$2" ;;
  esac
}

build_user=${SUDO_USER:-$(id -un)}
build_home=$(getent passwd "$build_user" | cut -d: -f6)
as_builder() {
  if [[ "$build_user" == "$(id -un)" ]]; then
    env PATH="$build_home/.cargo/bin:$PATH" "$@"
  else
    sudo -H -u "$build_user" env PATH="$build_home/.cargo/bin:$PATH" "$@"
  fi
}
has_build_toolchain() {
  local compiler rust_version
  as_builder cargo --version >/dev/null 2>&1 || return 1
  compiler=$(as_builder rustc --version 2>/dev/null) || return 1
  read -r _ rust_version _ <<< "$compiler"
  [[ "$(printf '%s\n' 1.92.0 "$rust_version" | sort -V | head -n1)" == 1.92.0 ]]
}

case "$FORMAT" in
  deb)
    # APT keeps usable indexes when an unrelated repository is temporarily unreachable.
    apt-get update
    packages=(build-essential dpkg pkg-config libxkbcommon-dev wl-clipboard xclip libnotify-bin acl ca-certificates)
    if apt-cache show libfontconfig-dev >/dev/null 2>&1; then
      packages+=(libfontconfig-dev)
    else
      packages+=(libfontconfig1-dev)
    fi
    if ! has_build_toolchain; then
      packages+=(cargo rustc)
    fi
    apt-get install -y --no-install-recommends "${packages[@]}"
    ;;
  rpm)
    check_tool rpmbuild rpm-build
    check_tool pkg-config pkgconf-pkg-config || true
    if ! pkg-config --exists fontconfig 2>/dev/null; then
      echo "==> Installing fontconfig development headers (required for Slint UI)…"
      dnf install -y fontconfig-devel 2>/dev/null || true
    fi
    if ! pkg-config --exists xkbcommon 2>/dev/null; then
      dnf install -y libxkbcommon-devel 2>/dev/null || true
    fi
    if ! command -v notify-send &>/dev/null; then
      echo "==> Installing notification tool (notify-send)…"
      dnf install -y libnotify 2>/dev/null || true
    fi
    if ! command -v wl-copy &>/dev/null || ! command -v xclip &>/dev/null; then
      echo "==> Installing clipboard tools (wl-clipboard, xclip)…"
      dnf install -y wl-clipboard xclip 2>/dev/null || true
    fi
    if ! has_build_toolchain; then dnf install -y cargo rust; fi
    ;;
esac

if ! has_build_toolchain; then
  echo "Rust 1.92 or newer and Cargo are required. Update the Rust toolchain for $build_user and rerun the installer." >&2
  exit 1
fi

echo "==> Building package (format: $FORMAT)…"
as_builder bash "$DIST_DIR/package.sh" "--$FORMAT"

case "$FORMAT" in
  deb)
    PKG="$DIST_DIR/$(deb_filename)"
    ;;
  rpm)
    PKG="$DIST_DIR/$(rpm_filename)"
    ;;
esac

if [[ -z "${PKG:-}" || ! -f "$PKG" ]]; then
  echo "error: package file not found after build."
  exit 1
fi

echo ""
echo "==> Installing $PKG"

# ── Install ───────────────────────────────────────────────────────────────────

case "$FORMAT" in
  deb)
    apt-get install -y --reinstall "$PKG"
    ;;
  rpm)
    installed=$(rpm -q --qf '%{NEVRA}' manguesechee 2>/dev/null) || installed=
    built=$(rpm -qp --qf '%{NEVRA}' "$PKG")
    if [[ "$installed" == "$built" ]]; then
      dnf reinstall -y "$PKG"
    else
      dnf install -y "$PKG"
    fi
    ;;
esac

# Both native packages invoke post-install.sh from their package hooks.
echo "==> Installation finished. Launch manguesechee-ui from your desktop session."
