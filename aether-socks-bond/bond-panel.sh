#!/usr/bin/env bash
set -u
umask 077

if (( EUID != 0 )) || [[ ! -d /run/systemd/system ]]; then
    echo "Run this menu with sudo on a systemd host." >&2
    exit 1
fi

source_dir="$(cd -- "$(dirname -- "$0")" && pwd)"
installer="$source_dir/install-service.sh"

accent='' dim='' reset=''
if [[ -t 1 && ${TERM:-dumb} != dumb ]]; then
    accent=$'\033[1;36m'
    dim=$'\033[2m'
    reset=$'\033[0m'
fi

detect_public_ip() {
    local candidate
    candidate=$(ip -4 route get 1.1.1.1 2>/dev/null |
        awk '{for(i=1;i<NF;i++) if ($i == "src") {print $(i+1); exit}}')
    if [[ -n $candidate ]] && is_public_ipv4 "$candidate"; then
        printf '%s\n' "$candidate"
        return
    fi
    candidate=$(curl -4 -fsS --noproxy '*' --max-time 5 https://api.ipify.org 2>/dev/null) || return 1
    is_public_ipv4 "$candidate" && printf '%s\n' "$candidate"
}

is_public_ipv4() {
    python3 -c 'import ipaddress,sys; ip=ipaddress.IPv4Address(sys.argv[1]); sys.exit(not ip.is_global or ip.is_multicast)' "$1" 2>/dev/null
}

port_free() {
    local listeners
    listeners=$(ss -Hltn "sport = :$1") && [[ -z $listeners ]]
}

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
    local file name
    local -a choices=()
    list_tunnels
    for file in /etc/systemd/system/aether-bond-*.service; do
        [[ -f $file ]] || continue
        name=${file##*/}
        name=${name#aether-bond-}
        choices+=("${name%.service}")
        printf '  [%s] %s\n' "${#choices[@]}" "${choices[-1]}"
    done
    if (( ${#choices[@]} == 0 )); then
        echo "No installed tunnels."
        return 1
    fi
    read -rp "Tunnel number or name: " selected || return 1
    if [[ $selected =~ ^[1-9][0-9]{0,4}$ ]] && (( selected <= ${#choices[@]} )); then
        selected=${choices[selected-1]}
    fi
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
    local role name ip override port service suggested
    printf '\n  [1] Foreign server  /  Gateway\n  [2] Iran server     /  MASQUE client\n\n'
    read -rp "Select role [1/2]: " role || return 1
    case $role in
        1|gateway) role=gateway ;;
        2|client) role=client ;;
        *) echo "Choose 1 or 2."; return 1 ;;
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
        if ip=$(detect_public_ip); then
            printf 'Detected public IPv4: %s\n' "$ip"
            read -rp "Press Enter to use it, or enter a different IPv4: " override || return 1
            ip=${override:-$ip}
        else
            read -rp "Public IPv4 could not be detected. Enter it: " ip || return 1
        fi
        suggested=''
        for port in 443 8443 2053 2083 9443; do
            if port_free "$port"; then
                suggested=$port
                break
            fi
        done
        if [[ -n $suggested && $suggested != 443 ]]; then
            printf 'TCP 443 is occupied. Suggested free TCP port: %s\n' "$suggested"
        fi
        read -rp "Gateway port${suggested:+ [$suggested]}: " port || return 1
        port=${port:-$suggested}
        if [[ ! $port =~ ^[1-9][0-9]{0,4}$ ]] || (( port > 65535 )); then
            echo "Enter a valid TCP port."
            return 1
        fi
        if ! port_free "$port"; then
            echo "TCP $port is occupied. Choose another port."
            return 1
        fi
        BOND_INSTANCE="$name" BOND_LISTEN_PORT="$port" bash "$installer" gateway-ip "$ip" &&
            printf '\n%sPairing token%s (paste it on the Iran server)\n' "$accent" "$reset" &&
            BOND_INSTANCE="$name" bash "$installer" pairing-token
    else
        read -rp "Gateway IP (Enter for new tokens): " ip || return 1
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
    read -rp "New gateway IP (Enter for new tokens): " ip || return 1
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
        rm -f -- "/etc/systemd/system/$unit" "/etc/systemd/system/$unit.d/50-bond-nofile.conf" \
            "/etc/systemd/system/$unit.d/60-bond-cdn.conf" \
            "/etc/systemd/system/$unit.d/61-bond-v2ray.conf" \
            "/etc/letsencrypt/renewal-hooks/deploy/60-bond-$selected" &&
        rm -rf -- "/etc/aether-bond/$selected" "/opt/aether-bond/$selected" &&
        systemctl daemon-reload &&
        echo "Tunnel removed."
}

extend_ipv6_peers() {
    local peers
    select_tunnel || return 1
    peers="/opt/aether-bond/$selected/peers-masque.txt"
    if [[ $selected != client* || ! -f $peers ]] ||
        ! grep -Fq -- '--aether-mode masque' "/etc/systemd/system/$unit"; then
        echo "Choose an installed MASQUE client."
        return 1
    fi
    python3 - "$peers" "$source_dir/peers-masque.txt" <<'PY'
import ipaddress
import os
import stat
import sys
import tempfile
from pathlib import Path

installed, bundled = map(Path, sys.argv[1:])
original = installed.read_text(encoding="utf-8")

def addresses(contents):
    for line in contents.splitlines():
        if entry := line.partition("#")[0].strip():
            yield ipaddress.ip_address(entry)

current = list(addresses(original))
seen = set(current)
new = [
    peer for peer in dict.fromkeys(addresses(bundled.read_text(encoding="ascii")))
    if peer.version == 6 and peer not in seen
]
if len(current) + len(new) > 10000:
    sys.exit("Adding the IPv6 candidates would exceed the 10,000-peer limit.")
if new:
    with tempfile.NamedTemporaryFile(
        mode="w", encoding="utf-8", dir=installed.parent, delete=False
    ) as staged:
        try:
            os.fchmod(staged.fileno(), stat.S_IMODE(installed.stat().st_mode))
            staged.write(original.rstrip() + "\n\n# Bundled IPv6 MASQUE candidates\n")
            staged.writelines(f"{peer}\n" for peer in new)
            staged.close()
            os.replace(staged.name, installed)
        finally:
            Path(staged.name).unlink(missing_ok=True)
print(f"Added {len(new)} IPv6 candidates. The client reads the list on its next discovery pass.")
PY
}

update_tunnel_core() (
    local directory staged backup limit override
    if [[ ${1:-} != selected ]]; then
        select_tunnel || return 1
    fi
    directory="/opt/aether-bond/$selected"
    [[ -f $directory/bond.py ]] || return 1
    if ! "$directory/.venv/bin/python" -c 'import ast, sys; ast.parse(open(sys.argv[1], encoding="utf-8").read())' "$source_dir/bond.py"; then
        return 1
    fi
    staged=$(mktemp -d "$directory/.update.XXXXXX") || return 1
    trap 'rm -rf -- "$staged"' EXIT
    backup="$staged/previous.py"
    if grep -Fq -- '--cdn-only' "/etc/systemd/system/$unit"; then
        echo "Legacy CDN-only instance. Install a MASQUE client before replacing this instance."
        return 1
    fi
    install -m 0644 "$source_dir/v2ray_transport.py" "$directory/" || return 1
    limit=$(systemctl show -p LimitNOFILESoft --value "$unit") || return 1
    if [[ $limit =~ ^[0-9]+$ ]] && (( limit < 16384 )); then
        override="/etc/systemd/system/$unit.d"
        install -d "$override" &&
            printf '[Service]\nLimitNOFILE=16384\n' > "$staged/nofile.conf" &&
            install -m 0644 "$staged/nofile.conf" "$override/50-bond-nofile.conf" &&
            systemctl daemon-reload || return 1
    fi
    cp -p -- "$directory/bond.py" "$backup" &&
        install -m 0644 "$source_dir/bond.py" "$staged/new.py" &&
        mv -f -- "$staged/new.py" "$directory/bond.py" || return 1
    if systemctl is-active --quiet "$unit" && ! systemctl restart "$unit"; then
        mv -f -- "$backup" "$directory/bond.py"
        systemctl restart "$unit"
        echo "Update failed. Previous core restored." >&2
        return 1
    fi
    if [[ $selected == gateway* ]]; then
        local old_dropin="/etc/systemd/system/$unit.d/60-bond-cdn.conf"
        local old_hook="/etc/letsencrypt/renewal-hooks/deploy/60-bond-$selected"
        if [[ -f $old_dropin || -f $old_hook ]]; then
            rm -f -- "$old_dropin" "$old_hook" "$directory/cdn-port" &&
                systemctl daemon-reload || return 1
        fi
    fi
    echo "Tunnel core updated."
)

select_masque_client() {
    select_tunnel || return 1
    if [[ $selected != client* ]] ||
        ! grep -Fq -- '--aether-mode masque' "/etc/systemd/system/$unit"; then
        echo "Choose an installed MASQUE client."
        return 1
    fi
}

configure_v2ray() (
    local action directory profile binary candidate private dropin staged
    printf '\n  [1] Turn V2Ray off (MASQUE only)\n  [2] Turn V2Ray on\n  [3] Save a VLESS link\n  [0] Back\n'
    read -rp "V2Ray action: " action || exit 1
    case $action in
        0) exit 0 ;;
        1|2|3) ;;
        *) echo "Invalid option."; exit 1 ;;
    esac
    select_masque_client || exit 1
    directory="/opt/aether-bond/$selected"
    private="/etc/aether-bond/$selected"
    dropin="/etc/systemd/system/$unit.d"
    umask 077
    if [[ $action == 1 ]]; then
        rm -f -- "$dropin/61-bond-v2ray.conf" || exit 1
        systemctl daemon-reload &&
            systemctl try-restart "$unit" &&
            echo "V2Ray is off. MASQUE only."
        exit
    fi
    staged=$(mktemp -d) || exit 1
    trap 'rm -rf -- "$staged"' EXIT
    printf '[Service]\nLoadCredential=v2ray-profile:%s/v2ray-profile\n' "$private" > "$staged/credential.conf" || exit 1
    if [[ $action == 2 ]]; then
        if [[ ! -s $private/v2ray-profile || ! -x $directory/xray ]]; then
            echo "No saved V2Ray configuration. Paste a VLESS link first."
            exit 1
        fi
        install -d -m 0755 "$dropin" &&
            install -m 0644 "$staged/credential.conf" "$dropin/61-bond-v2ray.conf" &&
            systemctl daemon-reload &&
            systemctl try-restart "$unit" &&
            echo "V2Ray is on. MASQUE + V2Ray configured."
        exit
    fi
    read -rsp "VLESS WS+TLS link: " profile || exit 1
    printf '\n'
    binary=$(command -v xray || true)
    for candidate in /usr/local/x-ui/bin/xray-linux-* /usr/local/bin/xray; do
        [[ -n $binary ]] && break
        [[ -f $candidate && -x $candidate ]] && binary=$candidate
    done
    if [[ -z $binary ]]; then
        read -rp "Path to the installed Xray executable: " binary || exit 1
    fi
    [[ -f $binary && -x $binary ]] || { echo "Xray executable not found."; exit 1; }
    if ! printf '%s\n' "$profile" | "$directory/.venv/bin/python" -c '
import sys
sys.path.insert(0, sys.argv[1])
from v2ray_transport import parse_link
try:
    parse_link(sys.stdin.readline(8193).strip())
except ValueError as error:
    sys.exit(str(error))
' "$source_dir"; then
        exit 1
    fi
    printf '%s\n' "$profile" > "$staged/profile"
    install -d -m 0755 "$dropin" &&
        install -m 0755 "$binary" "$directory/xray" &&
        install -m 0600 "$staged/profile" "$private/v2ray-profile" &&
        install -m 0644 "$staged/credential.conf" "$dropin/61-bond-v2ray.conf" &&
        systemctl daemon-reload &&
        echo "V2Ray profile saved. Apply with option 10."
)

configure_v2ray_edges() {
    local directory entries
    select_masque_client || return 1
    directory="/opt/aether-bond/$selected"
    read -rp "Cloudflare IPs separated by spaces (dns for the VLESS address): " entries || return 1
    if [[ $entries == dns ]]; then
        rm -f -- "$directory/v2ray-edges.txt" && echo "V2Ray endpoint discovery selected."
        return
    fi
    "$directory/.venv/bin/python" - "$source_dir" "$directory" "$entries" <<'PY'
import os
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, sys.argv[1])
from v2ray_transport import validate_edges

directory, entries = sys.argv[2:]
try:
    peers = validate_edges(entries.replace(",", " ").split())
except ValueError as error:
    sys.exit(str(error))
with tempfile.NamedTemporaryFile(mode="w", encoding="ascii", dir=directory, delete=False) as staged:
    try:
        os.fchmod(staged.fileno(), 0o644)
        staged.writelines(f"{peer}\n" for peer in peers)
        staged.close()
        os.replace(staged.name, Path(directory) / "v2ray-edges.txt")
    finally:
        Path(staged.name).unlink(missing_ok=True)
print(f"Saved {len(peers)} V2Ray candidates for the next discovery pass.")
PY
}

while true; do
    printf '\n%s========= AETHER BOND =========%s\n' "$accent" "$reset"
    printf '\n%sMonitor%s\n' "$dim" "$reset"
    printf '%s\n' '  [1] List tunnels' '  [2] Tunnel status' '  [3] Recent logs'
    printf '\n%sManage%s\n' "$dim" "$reset"
    printf '%s\n' '  [4] Install / add tunnel' '  [5] Change client destination' \
        '  [6] Show gateway pairing token' '  [7] Restart tunnel' \
        '  [8] Remove tunnel' '  [9] Add bundled IPv6 candidates' \
        ' [10] Update installed tunnel core' ' [11] V2Ray on/off and profile' \
        ' [12] Set V2Ray edge IPs' '  [0] Exit'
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
        9) extend_ipv6_peers ;;
        10) update_tunnel_core ;;
        11) configure_v2ray ;;
        12) configure_v2ray_edges ;;
        0) exit 0 ;;
        *) echo "Invalid option." ;;
    esac
done
