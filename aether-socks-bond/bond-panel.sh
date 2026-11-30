#!/usr/bin/env bash
set -u

if (( EUID != 0 )) || [[ ! -d /run/systemd/system ]]; then
    echo "Run with sudo on a systemd host." >&2
    exit 1
fi

source_dir=$(cd -- "$(dirname -- "$0")" && pwd) || exit 1

update_tunnel() {
    local file unit selected
    local -a units=()
    for file in /etc/systemd/system/aether-bond-*.service; do
        [[ -f "$file" ]] || continue
        unit=${file##*/}
        [[ "$unit" =~ ^aether-bond-(client|gateway)(-[a-z0-9][a-z0-9_-]*)?\.service$ ]] || continue
        units+=("$unit")
        printf '  [%s] %s\n' "${#units[@]}" "$unit"
    done
    if (( ${#units[@]} == 0 )); then
        echo "No installed Bond tunnels found." >&2
        return 1
    fi
    read -rp "Tunnel number: " selected || return 1
    if [[ ! "$selected" =~ ^[1-9][0-9]{0,3}$ ]] || (( selected > ${#units[@]} )); then
        echo "Invalid tunnel number." >&2
        return 1
    fi
    python3 "$source_dir/update-bond.py" "${units[selected-1]}"
}

while true; do
    printf '\nAETHER BOND\n [10] Update installed tunnel\n  [0] Exit\n'
    read -rp "Select: " action || exit 0
    case "$action" in
        10) update_tunnel ;;
        0) exit 0 ;;
        *) echo "Invalid option." ;;
    esac
done
