# Stop and disable the agent in every open user session before files go away,
# and drop the copies earlier versions made if nobody has edited them.
remove_agent_from_sessions() {
    local runtime uid user home
    for runtime in /run/user/*; do
        uid=${runtime##*/}
        [[ "$uid" =~ ^[0-9]+$ && "$uid" -ge 1000 ]] || continue
        user=$(id -nu "$uid" 2>/dev/null) || continue
        runuser -u "$user" -- env XDG_RUNTIME_DIR="$runtime" \
            systemctl --user disable --now manguesechee-agent ||
            echo "Could not stop manguesechee-agent for $user" >&2
        home=$(getent passwd "$user" | cut -d: -f6)
        remove_if_unchanged /usr/share/manguesechee/manguesechee-autostart.desktop \
            "$home/.config/autostart/manguesechee-ui.desktop"
    done
    remove_legacy_copies
}

remove_if_unchanged() {
    local original=$1 copy=$2
    if [[ -f "$copy" && -f "$original" ]] && cmp -s "$original" "$copy"; then
        rm -f "$copy"
    fi
}

# Earlier versions copied the vendor rules and unit into /etc, where they would
# keep overriding newer ones. Edited copies belong to the administrator.
remove_legacy_copies() {
    local copy
    remove_if_unchanged /usr/lib/systemd/user/manguesechee-agent.service \
        /etc/systemd/user/manguesechee-agent.service
    for copy in /etc/udev/rules.d/{70,99}-manguesechee.rules; do
        remove_if_unchanged /usr/lib/udev/rules.d/70-manguesechee.rules "$copy"
    done
}

# The old standalone installer started the agent from the desktop user's home.
migrate_legacy_agent_unit() {
    local unit=$1
    local target_home=$2
    shift 2
    if "$@" grep -Fxq "ExecStart=$target_home/.local/bin/manguesechee-agent" "$unit" 2>/dev/null; then
        "$@" sed -i 's|^ExecStart=.*[.]local/bin/manguesechee-agent$|ExecStart=/usr/bin/manguesechee-agent|' "$unit"
    fi
}
