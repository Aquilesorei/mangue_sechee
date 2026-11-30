# The old standalone installer started the agent from the desktop user's home.
migrate_legacy_agent_unit() {
    local unit=$1
    local target_home=$2
    shift 2
    if "$@" grep -Fxq "ExecStart=$target_home/.local/bin/manguesechee-agent" "$unit" 2>/dev/null; then
        "$@" sed -i 's|^ExecStart=.*[.]local/bin/manguesechee-agent$|ExecStart=/usr/bin/manguesechee-agent|' "$unit"
    fi
}
