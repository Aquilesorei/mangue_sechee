#!/usr/bin/env bash
# package.sh — build release binaries and create a .deb or .rpm package.
#
# Usage:
#   ./dist/package.sh          # auto-detect format from the current OS
#   ./dist/package.sh --deb    # force .deb  (requires dpkg-deb)
#   ./dist/package.sh --rpm    # force .rpm  (requires rpm-build)
#   ./dist/package.sh --rpm /tmp/packages  # write the package to a separate directory
#
# On Fedora/COSMIC:  sudo dnf install rpm-build
# On Ubuntu/Debian:  dpkg-deb is included with dpkg (pre-installed)
#
# Output: dist/manguesechee_<version>_<arch>.deb  or  .rpm

set -euo pipefail

# ── Config ────────────────────────────────────────────────────────────────────

NAME="manguesechee"
DESCRIPTION="Software KVM for Linux — control multiple machines with one keyboard and mouse"
MAINTAINER="Manguesechee contributors"
URL="https://github.com/manguesechee/manguesechee"
LICENSE="MIT OR Apache-2.0"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="$REPO_ROOT/dist"
OUTPUT_DIR="${2:-$DIST_DIR}"

source "$DIST_DIR/platform.sh"
VERSION="$package_version"
ARCH_RPM=$(uname -m)

# ── Format detection ──────────────────────────────────────────────────────────

FORMAT="${1:-auto}"
case "$FORMAT" in
  --deb) FORMAT=deb ;;
  --rpm) FORMAT=rpm ;;
  auto) FORMAT=$(package_format) ;;
  *)
    echo "Usage: $0 [--deb|--rpm]"
    exit 1
    ;;
esac

echo "==> Format : $FORMAT"
echo "==> Version: $VERSION"

# ── Check build tool is present ───────────────────────────────────────────────

case "$FORMAT" in
  deb)
    if ! command -v dpkg-deb &>/dev/null; then
      echo "error: dpkg-deb not found. Install: sudo apt install dpkg"
      exit 1
    fi
    if ! command -v pkg-config &>/dev/null || ! pkg-config --exists fontconfig 2>/dev/null; then
      echo "error: fontconfig development libraries not found."
      echo "  Install via: sudo apt install -y pkg-config libfontconfig1-dev libxkbcommon-dev"
      exit 1
    fi
    ;;
  rpm)
    if ! command -v rpmbuild &>/dev/null; then
      echo "error: rpmbuild not found. Install: sudo dnf install rpm-build"
      exit 1
    fi
    if ! command -v pkg-config &>/dev/null || ! pkg-config --exists fontconfig 2>/dev/null; then
      echo "error: fontconfig development libraries not found."
      echo "  Install via: sudo dnf install -y pkgconf-pkg-config fontconfig-devel libxkbcommon-devel"
      exit 1
    fi
    ;;
esac

# ── Build release binaries ────────────────────────────────────────────────────

echo ""
echo "==> Building release binaries…"
cd "$REPO_ROOT"
cargo build --release --workspace --locked

AGENT_BIN="$REPO_ROOT/target/release/manguesechee-agent"
UI_BIN="$REPO_ROOT/target/release/manguesechee-ui"
CLI_BIN="$REPO_ROOT/target/release/manguesechee-cli"
ICON_256="$REPO_ROOT/assets/icons/manguesechee-256.png"
ICON_48="$REPO_ROOT/assets/icons/manguesechee-48.png"
DESKTOP="$DIST_DIR/manguesechee-ui.desktop"
AUTOSTART="$DIST_DIR/manguesechee-autostart.desktop"
SERVICE="$DIST_DIR/manguesechee-agent.service"
UDEV="$DIST_DIR/99-manguesechee.rules"
MODULES="$DIST_DIR/manguesechee-modules.conf"

for f in "$AGENT_BIN" "$UI_BIN" "$CLI_BIN"; do
  [[ -f "$f" ]] || { echo "error: binary not found: $f"; exit 1; }
done

# ── .deb ─────────────────────────────────────────────────────────────────────

build_deb() {
  local filename PKG ARCH_DEB
  filename=$(deb_filename)
  PKG="${filename%.deb}"
  ARCH_DEB=$(dpkg --print-architecture)
  local STAGE="$DIST_DIR/.stage_deb/$PKG"

  rm -rf "$STAGE"

  install -Dm755 "$AGENT_BIN"  "$STAGE/usr/bin/manguesechee-agent"
  install -Dm755 "$UI_BIN"     "$STAGE/usr/bin/manguesechee-ui"
  install -Dm755 "$CLI_BIN"    "$STAGE/usr/bin/manguesechee-cli"
  install -Dm755 "$DIST_DIR/post-install.sh" "$STAGE/usr/lib/manguesechee/post-install.sh"
  install -Dm644 "$DIST_DIR/agent-service.sh" "$STAGE/usr/lib/manguesechee/agent-service.sh"
  install -Dm644 "$SERVICE"    "$STAGE/usr/lib/systemd/user/manguesechee-agent.service"
  install -Dm644 "$UDEV"       "$STAGE/usr/lib/udev/rules.d/70-manguesechee.rules"
  install -Dm644 "$MODULES"    "$STAGE/usr/lib/modules-load.d/manguesechee.conf"
  install -Dm644 "$DESKTOP"    "$STAGE/usr/share/applications/manguesechee-ui.desktop"
  install -Dm644 "$AUTOSTART"  "$STAGE/etc/xdg/autostart/manguesechee-ui.desktop"
  install -Dm644 "$AUTOSTART"  "$STAGE/usr/share/manguesechee/manguesechee-autostart.desktop"
  install -Dm644 "$ICON_256"   "$STAGE/usr/share/icons/hicolor/256x256/apps/manguesechee.png"
  install -Dm644 "$ICON_48"    "$STAGE/usr/share/icons/hicolor/48x48/apps/manguesechee.png"
  install -Dm644 "$REPO_ROOT/README.md" "$STAGE/usr/share/doc/manguesechee/README.md"
  install -Dm644 "$REPO_ROOT/LICENSE-MIT" "$STAGE/usr/share/doc/manguesechee/LICENSE-MIT"
  install -Dm644 "$REPO_ROOT/LICENSE-APACHE" "$STAGE/usr/share/doc/manguesechee/LICENSE-APACHE"

  mkdir -p "$STAGE/DEBIAN"

  cat > "$STAGE/DEBIAN/control" << EOF
Package: manguesechee
Version: $VERSION
Architecture: $ARCH_DEB
Maintainer: $MAINTAINER
Depends: libc6, libgcc-s1, libfontconfig1, libxkbcommon0
Recommends: wl-clipboard, xclip, libnotify-bin
Description: $DESCRIPTION
Homepage: $URL
EOF

  echo /etc/xdg/autostart/manguesechee-ui.desktop > "$STAGE/DEBIAN/conffiles"

  cat > "$STAGE/DEBIAN/postinst" << 'EOF'
#!/bin/sh
set -e
if [ -x /usr/lib/manguesechee/post-install.sh ]; then
    /usr/lib/manguesechee/post-install.sh ||
        echo "manguesechee: setup is incomplete, see the messages above" >&2
fi
exit 0
EOF
  chmod 755 "$STAGE/DEBIAN/postinst"

  cat > "$STAGE/DEBIAN/prerm" << 'EOF'
#!/bin/sh
set -e
# An upgrade keeps the user's service choices.
if [ "$1" = remove ]; then
    bash -c '. /usr/lib/manguesechee/agent-service.sh && remove_agent_from_sessions' ||
        echo "manguesechee: some user services may still be running" >&2
fi
exit 0
EOF
  chmod 755 "$STAGE/DEBIAN/prerm"

  local OUT="$OUTPUT_DIR/${PKG}.deb"
  dpkg-deb --build --root-owner-group "$STAGE" "$OUT"
  rm -rf "$DIST_DIR/.stage_deb"

  echo ""
  echo "==> Package: $OUT"
  du -h "$OUT"
}

# ── .rpm ─────────────────────────────────────────────────────────────────────

build_rpm() {
  local RPMBUILD="$DIST_DIR/.stage_rpm"
  rm -rf "$RPMBUILD"
  mkdir -p "$RPMBUILD"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS}

  local SPEC="$RPMBUILD/SPECS/manguesechee.spec"

  cat > "$SPEC" << EOF
Name:           manguesechee
Version:        $VERSION
Release:        1%{?dist}
Summary:        $DESCRIPTION
License:        $LICENSE
URL:            $URL
BuildArch:      $ARCH_RPM
Recommends:     wl-clipboard, xclip, libnotify

%description
$DESCRIPTION

%install
install -Dm755 $AGENT_BIN                   %{buildroot}/usr/bin/manguesechee-agent
install -Dm755 $UI_BIN                      %{buildroot}/usr/bin/manguesechee-ui
install -Dm755 $CLI_BIN                     %{buildroot}/usr/bin/manguesechee-cli
install -Dm755 $DIST_DIR/post-install.sh    %{buildroot}/usr/lib/manguesechee/post-install.sh
install -Dm644 $DIST_DIR/agent-service.sh   %{buildroot}/usr/lib/manguesechee/agent-service.sh
install -Dm644 $SERVICE                     %{buildroot}/usr/lib/systemd/user/manguesechee-agent.service
install -Dm644 $UDEV                        %{buildroot}/usr/lib/udev/rules.d/70-manguesechee.rules
install -Dm644 $MODULES                     %{buildroot}/usr/lib/modules-load.d/manguesechee.conf
install -Dm644 $DESKTOP                     %{buildroot}/usr/share/applications/manguesechee-ui.desktop
install -Dm644 $AUTOSTART                   %{buildroot}/etc/xdg/autostart/manguesechee-ui.desktop
install -Dm644 $AUTOSTART                   %{buildroot}/usr/share/manguesechee/manguesechee-autostart.desktop
install -Dm644 $ICON_256                    %{buildroot}/usr/share/icons/hicolor/256x256/apps/manguesechee.png
install -Dm644 $ICON_48                     %{buildroot}/usr/share/icons/hicolor/48x48/apps/manguesechee.png
install -Dm644 $REPO_ROOT/README.md          %{buildroot}/usr/share/doc/manguesechee/README.md
install -Dm644 $REPO_ROOT/LICENSE-MIT        %{buildroot}/usr/share/doc/manguesechee/LICENSE-MIT
install -Dm644 $REPO_ROOT/LICENSE-APACHE     %{buildroot}/usr/share/doc/manguesechee/LICENSE-APACHE

%files
/usr/bin/manguesechee-agent
/usr/bin/manguesechee-ui
/usr/bin/manguesechee-cli
/usr/lib/manguesechee/post-install.sh
/usr/lib/manguesechee/agent-service.sh
/usr/lib/systemd/user/manguesechee-agent.service
/usr/lib/udev/rules.d/70-manguesechee.rules
/usr/lib/modules-load.d/manguesechee.conf
/usr/share/applications/manguesechee-ui.desktop
%config(noreplace) /etc/xdg/autostart/manguesechee-ui.desktop
/usr/share/manguesechee/manguesechee-autostart.desktop
/usr/share/icons/hicolor/256x256/apps/manguesechee.png
/usr/share/icons/hicolor/48x48/apps/manguesechee.png
/usr/share/doc/manguesechee/README.md
%license /usr/share/doc/manguesechee/LICENSE-MIT
%license /usr/share/doc/manguesechee/LICENSE-APACHE

%post
if [ -x /usr/lib/manguesechee/post-install.sh ]; then
    /usr/lib/manguesechee/post-install.sh ||
        echo "manguesechee: setup is incomplete, see the messages above" >&2
fi

%preun
# \$1 is 0 on removal and 1 on upgrade, which keeps the user's service choices.
if [ "\$1" = 0 ]; then
    . /usr/lib/manguesechee/agent-service.sh && remove_agent_from_sessions ||
        echo "manguesechee: some user services may still be running" >&2
fi

%changelog
* $(date '+%a %b %d %Y') $MAINTAINER - $VERSION-1
- Initial package
EOF

  rpmbuild \
    --define "_topdir $RPMBUILD" \
    --bb "$SPEC"

  local filename OUT
  filename=$(rpm_filename)
  OUT="$OUTPUT_DIR/$filename"
  mv "$RPMBUILD/RPMS/$ARCH_RPM/$filename" "$OUT"
  rm -rf "$RPMBUILD"
  echo ""
  echo "==> Package: $OUT"
  du -h "$OUT"
}

# ── Dispatch ──────────────────────────────────────────────────────────────────

mkdir -p "$OUTPUT_DIR"
case "$FORMAT" in
  deb) build_deb ;;
  rpm) build_rpm ;;
esac
