#!/usr/bin/env bash
# post-install.sh
# Automated system configuration for Manguesechee.
# Idempotent: detects existing configuration and skips redundant steps.

set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/agent-service.sh"

# ── 1. Identify Target User ──────────────────────────────────────────────────

# Only the account that explicitly asked for the installation is configured:
# guessing one on a shared machine would grant input access to a stranger.
find_target_user() {
    if [[ -n "${SUDO_USER:-}" && "$SUDO_USER" != "root" ]]; then
        echo "$SUDO_USER"
    elif [[ -n "${PKEXEC_UID:-}" && "$PKEXEC_UID" -ne 0 ]]; then
        id -nu "$PKEXEC_UID"
    fi
}

PROBLEMS=0
problem() {
    echo "    ✗ $*" >&2
    PROBLEMS=$((PROBLEMS + 1))
}

TARGET_USER=$(find_target_user)
FIRST_INSTALL=false
if [[ -z "$TARGET_USER" ]]; then
    echo "No requesting user. Each desktop user who wants Manguesechee runs:"
    echo "    sudo usermod -aG input,uinput \"\$USER\"    # then sign in again"
    echo "    systemctl --user enable --now manguesechee-agent"
    TARGET_UID=""
    TARGET_HOME=""
else
    TARGET_UID=$(id -u "$TARGET_USER")
    TARGET_HOME=$(getent passwd "$TARGET_USER" | cut -d: -f6)
    [[ -f "$TARGET_HOME/.config/manguesechee/config.toml" ]] || FIRST_INSTALL=true
    echo "==> Configuring for user: $TARGET_USER (uid=$TARGET_UID)"
fi

# ── 2. User Groups (Input & Uinput) ──────────────────────────────────────────

if [[ -n "$TARGET_USER" ]]; then
    CURRENT_GROUPS=$(id -nG "$TARGET_USER" 2>/dev/null || echo "")
    if [[ "$CURRENT_GROUPS" =~ (^|[[:space:]])input([[:space:]]|$) ]] && \
       [[ "$CURRENT_GROUPS" =~ (^|[[:space:]])uinput([[:space:]]|$) ]]; then
        echo "    ✓ User $TARGET_USER already in input and uinput groups"
    else
        echo "==> Adding $TARGET_USER to input and uinput groups…"
        groupadd -f input  2>/dev/null || true
        groupadd -f uinput 2>/dev/null || true
        if usermod -aG input,uinput "$TARGET_USER"; then
            echo "    ✓ Added $TARGET_USER to groups: input, uinput"
        else
            problem "could not add $TARGET_USER to the input and uinput groups"
        fi
    fi
fi

# ── 3. Udev and Kernel Modules ───────────────────────────────────────────────

echo "==> Loading udev rules and the uinput module…"
# The package ships the rules and modules-load entry under /usr/lib.
remove_legacy_copies
udevadm control --reload-rules || problem "could not reload udev rules"
udevadm trigger --subsystem-match=input || problem "could not apply udev rules to input devices"
udevadm trigger --subsystem-match=misc || problem "could not apply udev rules to uinput"
modprobe uinput || problem "could not load the uinput module"

# Grant immediate read/write permissions
chmod 0660 /dev/uinput 2>/dev/null || true
if [[ -n "$TARGET_USER" ]]; then
    setfacl -m u:"$TARGET_USER":rw /dev/uinput 2>/dev/null || true
    for dev in /dev/input/event*; do
        setfacl -m u:"$TARGET_USER":rw "$dev" 2>/dev/null || true
    done
fi
echo "    ✓ udev rules applied, permissions granted, and uinput persistent"

# ── 4. Firewall (Ports 24800/tcp and 5353/udp) ───────────────────────────────

if command -v firewall-cmd &>/dev/null && firewall-cmd --state &>/dev/null; then
    opened=false
    for port in 24800/tcp 5353/udp; do
        if firewall-cmd --permanent --query-port="$port" &>/dev/null; then
            continue
        fi
        if firewall-cmd --permanent --add-port="$port" --quiet; then
            opened=true
        else
            problem "could not open $port in firewalld"
        fi
    done
    if [[ "$opened" == true ]]; then
        firewall-cmd --reload --quiet || problem "could not reload firewalld"
    fi
elif command -v ufw &>/dev/null; then
    for port in 24800/tcp 5353/udp; do
        # `ufw allow` is idempotent.
        ufw allow "$port" >/dev/null || problem "could not open $port in ufw"
    done
fi

# Clipboard utilities are declared by the package. Package hooks run under the
# package manager's lock and must not start another package transaction.

# ── 6. User Configuration File ───────────────────────────────────────────────

if [[ -n "$TARGET_USER" && -n "$TARGET_HOME" ]]; then
    CFG_DIR="$TARGET_HOME/.config/manguesechee"
    CFG_FILE="$CFG_DIR/config.toml"

    if [[ -f "$CFG_FILE" ]]; then
        # If device.name was previously empty, fix it
        if grep -qE '^\s*name\s*=\s*""' "$CFG_FILE" 2>/dev/null; then
            HOST=$(hostname -s 2>/dev/null || hostname 2>/dev/null || uname -n 2>/dev/null || echo "manguesechee-device")
            runuser -u "$TARGET_USER" -- sed -i "s/^\s*name\s*=\s*\"\".*/name = \"$HOST\"/" "$CFG_FILE"
            echo "    ✓ Updated empty device.name in $CFG_FILE to \"$HOST\""
        else
            echo "    ✓ Existing config preserved at $CFG_FILE"
        fi
    else
        runuser -u "$TARGET_USER" -- mkdir -p "$CFG_DIR"
        HOST=$(hostname -s 2>/dev/null || hostname 2>/dev/null || uname -n 2>/dev/null || echo "manguesechee-device")
        runuser -u "$TARGET_USER" -- tee "$CFG_FILE" >/dev/null << EOF
[device]
name = "$HOST"

[network]
discovery = true
port = 24800

[screen]
width  = 1920
height = 1080

[input]
enabled = true

[clipboard]
enabled = true

peers = []
EOF
        echo "    ✓ Created default config at $CFG_FILE (name = \"$HOST\")"
    fi
fi

# ── 7. Systemd User Service ──────────────────────────────────────────────────

if [[ -n "$TARGET_USER" && -n "$TARGET_UID" ]]; then
    migrate_legacy_agent_unit /etc/systemd/user/manguesechee-agent.service "$TARGET_HOME"
    migrate_legacy_agent_unit "$TARGET_HOME/.config/systemd/user/manguesechee-agent.service.d/override.conf" "$TARGET_HOME" \
        runuser -u "$TARGET_USER" --
    if [[ "$FIRST_INSTALL" == true ]]; then
        loginctl enable-linger "$TARGET_USER" || problem "could not enable lingering for $TARGET_USER"
    fi
    user_systemctl() {
        runuser -u "$TARGET_USER" -- env XDG_RUNTIME_DIR="/run/user/$TARGET_UID" systemctl --user "$@"
    }
    # An upgrade restarts a running agent but never re-enables one that the
    # user turned off.
    start_agent() {
        user_systemctl daemon-reload || return 1
        if [[ "$FIRST_INSTALL" == true ]]; then
            user_systemctl enable manguesechee-agent && user_systemctl restart manguesechee-agent || return 1
        else
            user_systemctl try-restart manguesechee-agent || return 1
            user_systemctl is-active --quiet manguesechee-agent || return 0
        fi
        agent_pid=$(user_systemctl show -p MainPID --value manguesechee-agent) &&
            [[ "/proc/$agent_pid/exe" -ef /usr/bin/manguesechee-agent ]]
    }
    if start_agent; then
        echo "    ✓ manguesechee-agent service up to date"
    else
        problem "the installed agent could not be verified. In your desktop session, run: systemctl --user daemon-reload && systemctl --user restart manguesechee-agent"
    fi
fi

# ── 8. Desktop Autostart (UI & System Tray) ──────────────────────────────────

# The system-wide entry is a package file under /etc/xdg/autostart; the package
# manager keeps local edits to it.

# User-level autostart entry for the active desktop user (only if not already present)
if [[ "$FIRST_INSTALL" == true && -f /etc/xdg/autostart/manguesechee-ui.desktop ]]; then
    USER_AUTOSTART="$TARGET_HOME/.config/autostart"
    runuser -u "$TARGET_USER" -- mkdir -p "$USER_AUTOSTART"
    if [[ ! -f "$USER_AUTOSTART/manguesechee-ui.desktop" ]]; then
        runuser -u "$TARGET_USER" -- cp /etc/xdg/autostart/manguesechee-ui.desktop "$USER_AUTOSTART/"
        echo "    ✓ Desktop autostart configured (~/.config/autostart/manguesechee-ui.desktop)"
    else
        echo "    ✓ User autostart already exists at $USER_AUTOSTART/manguesechee-ui.desktop (preserved)"
    fi
fi

# ── 9. Icon and Desktop Database ─────────────────────────────────────────────

gtk-update-icon-cache -f -t /usr/share/icons/hicolor 2>/dev/null || true
update-desktop-database /usr/share/applications 2>/dev/null || true
echo "    ✓ Desktop and icon caches refreshed"

echo ""
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
if [[ "$PROBLEMS" -gt 0 ]]; then
    echo " Manguesechee is installed, but $PROBLEMS setup step(s) failed (see above)."
    echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
    exit 1
fi
echo " Manguesechee is ready to use!"
echo "━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━"
