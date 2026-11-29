#!/usr/bin/env bash
set -u
umask 077

if (( EUID != 0 )) || [[ ! -d /run/systemd/system ]]; then
    echo "Run this menu with sudo on a systemd host." >&2
    exit 1
fi

installer="$(cd -- "$(dirname -- "$0")" && pwd)/install-service.sh"

list_tunnels() {
    local file unit service port state enabled
    printf '%-27s %-8s %-12s %s\n' "Tunnel" "Port" "State" "Startup"
    for file in /etc/systemd/system/aether-bond-*.service; do
        [[ -f $file ]] || continue
        unit=${file##*/}
        service=${unit#aether-bond-}
        service=${service%.service}
        port=-
        if [[ -r /etc/aether-bond/$service/port ]]; then
            read -r port < "/etc/aether-bond/$service/port"
        elif [[ $service == client ]]; then
            port=1080
        fi
        state=$(systemctl is-active "$unit")
        enabled=$(systemctl is-enabled "$unit")
        printf '%-27s %-8s %-12s %s\n' "$service" "$port" "$state" "$enabled"
    done
}

select_tunnel() {
    list_tunnels
    read -rp "Tunnel name: " selected || return 1
    if [[ ! $selected =~ ^(client|gateway)(-[a-z0-9][a-z0-9_-]{0,31})?$ ]] ||
        [[ ! -f /etc/systemd/system/aether-bond-$selected.service ]]; then
        echo "Tunnel not found." >&2
        return 1
    fi
    unit="aether-bond-$selected.service"
}

tunnel_status() {
    local invocation
    select_tunnel || return 1
    systemctl status --no-pager "$unit"
    invocation=$(systemctl show -p InvocationID --value "$unit")
    if [[ $selected == client* && -n $invocation && $invocation != 00000000000000000000000000000000 ]]; then
        journalctl "_SYSTEMD_INVOCATION_ID=$invocation" --no-pager -o cat |
            awk '/^Path (online|offline) / {last=$0} END {if (last) print last; else print "No path has connected in this service run."}'
    fi
}

install_tunnel() {
    local role name ip port service
    read -rp "Role (client/gateway): " role || return 1
    case $role in
        client|gateway) ;;
        *) echo "Enter client or gateway."; return 1 ;;
    esac
    read -rp "Name (blank for default): " name || return 1
    if [[ -n $name && ! $name =~ ^[a-z0-9][a-z0-9_-]{0,31}$ ]]; then
        echo "Invalid tunnel name."
        return 1
    fi
    service=$role${name:+-$name}
    if [[ -f /etc/systemd/system/aether-bond-$service.service ]]; then
        echo "Tunnel already exists. Use Change destination for an installed client."
        return 1
    fi
    if [[ $role == gateway ]]; then
        read -rp "Public IPv4 of this gateway: " ip || return 1
        read -rp "Gateway port [443]: " port || return 1
        BOND_INSTANCE="$name" BOND_LISTEN_PORT="${port:-443}" bash "$installer" gateway-ip "$ip" &&
            BOND_INSTANCE="$name" bash "$installer" pairing-token
    else
        read -rp "Foreign gateway IP: " ip || return 1
        read -rp "Local SOCKS port [1080]: " port || return 1
        BOND_INSTANCE="$name" BOND_LISTEN_PORT="${port:-1080}" bash "$installer" pair "$ip"
    fi
}

change_destination() (
    local ip name port health startup service_dir backup invocation previous_invocation
    select_tunnel || return 1
    if [[ $selected != client && $selected != client-* ]]; then
        echo "Choose an installed client tunnel."
        return 1
    fi
    name=${selected#client}
    name=${name#-}
    service_dir="/etc/aether-bond/$selected"
    port=1080
    if [[ -r $service_dir/port ]]; then
        read -r port < "$service_dir/port"
    fi
    read -rp "New foreign gateway IP: " ip || return 1
    backup=$(mktemp -d) || return 1
    if ! cp -a -- "$service_dir" "$backup/settings" ||
        ! cp -a -- "/etc/systemd/system/$unit" "$backup/unit"; then
        rm -rf -- "$backup"
        return 1
    fi
    previous_invocation=$(systemctl show -p InvocationID --value "$unit")
    health=$(systemctl is-active "$unit")
    startup=$(systemctl is-enabled "$unit")
    rollback() {
        echo "Restoring the previous destination."
        systemctl stop "$unit"
        rm -f -- "$service_dir/gateway-ca.pem" "$service_dir/port" "$service_dir/token"
        if cp -a -- "$backup/settings/." "$service_dir/" &&
            cp -a -- "$backup/unit" "/etc/systemd/system/$unit" &&
            systemctl daemon-reload &&
            { [[ $startup != disabled ]] || systemctl disable "$unit"; } &&
            { [[ $health != active ]] || systemctl start "$unit"; }; then
            rm -rf -- "$backup"
        else
            echo "Restore failed. Backup retained at $backup." >&2
        fi
    }
    trap rollback EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    BOND_INSTANCE="$name" BOND_LISTEN_PORT="$port" bash "$installer" pair "$ip" || return 1
    invocation=$(systemctl show -p InvocationID --value "$unit")
    if [[ -z $invocation || $invocation == "$previous_invocation" ]]; then
        return 1
    fi
    echo "Waiting for an authenticated MASQUE path on the new gateway..."
    for ((attempt=0; attempt<75; attempt++)); do
        if journalctl "_SYSTEMD_INVOCATION_ID=$invocation" --no-pager -o cat |
            grep 'Path online .*transport=WARP/masque' >/dev/null; then
            trap - EXIT
            rm -rf -- "$backup"
            echo "Destination changed. Local SOCKS port: $port"
            return 0
        fi
        sleep 1
    done
    echo "No authenticated MASQUE path opened within 75 seconds." >&2
    return 1
)

remove_tunnel() {
    local answer
    select_tunnel || return 1
    read -rp "Type $selected to remove the service, configuration and local state: " answer || return 1
    [[ $answer == "$selected" ]] || return 1
    systemctl disable --now "$unit" &&
        systemctl clean --what=state "$unit" &&
        rm -f -- "/etc/systemd/system/$unit" &&
        rm -rf -- "/etc/aether-bond/$selected" "/opt/aether-bond/$selected" &&
        systemctl daemon-reload &&
        echo "Tunnel removed."
}

while true; do
    printf '\nAether Bond\n'
    printf '%s\n' '1) List tunnels' '2) Tunnel status' '3) Recent logs' \
        '4) Install / add tunnel' '5) Change client destination' \
        '6) Show gateway pairing token' '7) Restart tunnel' \
        '8) Remove tunnel' '0) Exit'
    read -rp "Select: " action || exit 0
    case $action in
        1) list_tunnels ;;
        2) tunnel_status ;;
        3) select_tunnel && journalctl -u "$unit" -n 40 --no-pager ;;
        4) install_tunnel ;;
        5) change_destination ;;
        6) if select_tunnel && [[ $selected == gateway || $selected == gateway-* ]]; then
               name=${selected#gateway}
               BOND_INSTANCE="${name#-}" bash "$installer" pairing-token
           fi ;;
        7) select_tunnel && systemctl restart "$unit" ;;
        8) remove_tunnel ;;
        0) exit 0 ;;
        *) echo "Invalid option." ;;
    esac
done
