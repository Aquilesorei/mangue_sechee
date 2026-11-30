# Shared by the native package builder and installer.
package_format() {
    local ID= ID_LIKE= family
    if [[ -r /etc/os-release ]]; then
        . /etc/os-release
    elif [[ -r /usr/lib/os-release ]]; then
        . /usr/lib/os-release
    fi
    for family in "$ID" $ID_LIKE; do
        case "$family" in
            kali|debian|ubuntu) echo deb; return ;;
            fedora|rhel|centos|suse|opensuse*) echo rpm; return ;;
        esac
    done
    if command -v apt-get >/dev/null || command -v dpkg-deb >/dev/null; then
        echo deb
    elif command -v dnf >/dev/null || command -v rpmbuild >/dev/null; then
        echo rpm
    else
        echo "Cannot detect the native package format. Specify --deb or --rpm." >&2
        return 1
    fi
}

package_version=0.2.0

deb_filename() {
    local arch
    arch=$(dpkg --print-architecture) || return 1
    printf 'manguesechee_%s_%s.deb\n' "$package_version" "$arch"
}

rpm_filename() {
    printf 'manguesechee-%s-1%s.%s.rpm\n' "$package_version" "$(rpm --eval '%{?dist}')" "$(uname -m)"
}
