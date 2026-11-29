#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
    echo "Usage: sudo bash install-service.sh gateway CERT KEY"
    echo "       sudo bash install-service.sh gateway-ip PUBLIC_IPV4"
    echo "       sudo bash install-service.sh gateway --behind-proxy"
    echo "       sudo bash install-service.sh pairing-token [NAME]"
    echo "       sudo bash install-service.sh pair [GATEWAY_IP]"
    echo "       sudo bash install-service.sh pair-cdn WSS_URL"
    echo "       sudo bash install-service.sh client WSS_URL [CA_FILE|-] [ENDPOINTS_FILE]"
    echo "       sudo bash install-service.sh client-masque WSS_URL CA_FILE|- [PEER_FILE]"
    echo "       sudo bash install-service.sh client-wireguard WSS_URL CA_FILE|- [PEER_FILE]"
}

if (( EUID != 0 )) || [[ ! -d /run/systemd/system ]]; then
    echo "Run with sudo on a host running systemd." >&2
    exit 1
fi

role=${1:-}
source_dir=$(cd -- "$(dirname -- "$0")" && pwd)
instance=${BOND_INSTANCE:-}
listen_override=${BOND_LISTEN_PORT:-}
if [[ $role == pairing-token && $# -eq 2 ]]; then
    instance=$2
fi
if [[ -n $instance && ! $instance =~ ^[a-z0-9][a-z0-9_-]{0,31}$ ]]; then
    echo "Invalid tunnel name." >&2
    exit 2
fi
if [[ -n $listen_override ]] &&
    { [[ ! $listen_override =~ ^[1-9][0-9]{0,4}$ ]] || (( listen_override > 65535 )); }; then
    echo "Invalid TCP port." >&2
    exit 2
fi
suffix=${instance:+-$instance}
if [[ $role == pairing-token && $# -le 2 ]]; then
    gateway_dir=/etc/aether-bond/gateway$suffix
    if [[ ! -s $gateway_dir/token || ! -s $gateway_dir/gateway-cert.pem ]]; then
        echo "Install the gateway with its TLS certificate before generating a pairing token." >&2
        exit 1
    fi
    openssl x509 -in "$gateway_dir/gateway-cert.pem" -checkend 0 -noout >/dev/null
    python3 - "$gateway_dir" <<'PY'
import base64
import json
import sys
from pathlib import Path

directory = Path(sys.argv[1])
payload = {
    "token": (directory / "token").read_text(encoding="ascii").strip(),
    "certificate": (directory / "gateway-cert.pem").read_text(encoding="ascii"),
}
port_file = directory / "port"
if port_file.exists():
    payload["port"] = int(port_file.read_text(encoding="ascii"))
host_file = directory / "gateway-ip"
if host_file.exists():
    payload["host"] = host_file.read_text(encoding="ascii").strip()
print("bond1." + base64.urlsafe_b64encode(json.dumps(payload).encode("ascii")).decode("ascii").rstrip("="))
PY
    exit
fi
if [[ ( $role == pair && $# -le 2 ) || ( $role == pair-cdn && $# -eq 2 ) ]]; then
    pairing_dir=$(mktemp -d)
    trap 'rm -rf -- "$pairing_dir"' EXIT
    if [[ -n ${BOND_PAIRING_TOKEN_FILE:-} ]]; then
        pairing_token=$(<"$BOND_PAIRING_TOKEN_FILE")
    else
        read -rsp 'Pairing token: ' pairing_token </dev/tty
        echo >&2
    fi
    if ! gateway_pair=$(printf '%s\n' "$pairing_token" | python3 -c '
import base64
import ipaddress
import json
import re
import sys
from pathlib import Path
from urllib.parse import urlsplit

try:
    directory = Path(sys.argv[2])
    token = sys.stdin.readline(32769).strip()
    if len(token) > 32768 or not token.startswith("bond1."):
        raise ValueError
    data = token[6:]
    payload = json.loads(base64.b64decode(data + "=" * (-len(data) % 4), altchars=b"-_", validate=True))
    if sys.argv[3] == "pair-cdn":
        url = urlsplit(sys.argv[1])
        if (
            url.scheme != "wss" or not url.hostname or "." not in url.hostname
            or not re.fullmatch(r"[A-Za-z0-9.-]+", url.hostname)
            or url.username or url.password or (url.port or 443) not in {443, 2053, 2083, 2087, 2096, 8443}
            or url.path != "/bond" or url.query or url.fragment
        ):
            raise ValueError
        try:
            ipaddress.ip_address(url.hostname)
        except ValueError:
            pass
        else:
            raise ValueError
        address = None
    else:
        address = ipaddress.ip_address(sys.argv[1] or payload["host"])
        if "%" in str(address):
            raise ValueError
    secret, certificate = payload["token"], payload["certificate"]
    port = payload.get("port", 443)
    if type(port) is not int or not 1 <= port <= 65535:
        raise ValueError
    if not re.fullmatch(r"[A-Za-z0-9_-]{32,}", secret):
        raise ValueError
    if not certificate.startswith("-----BEGIN CERTIFICATE-----"):
        raise ValueError
    (directory / "token").write_text(secret + "\n", encoding="ascii")
    (directory / "ca.pem").write_text(certificate, encoding="ascii")
except (ValueError, AttributeError, KeyError, TypeError):
    sys.exit("Invalid gateway IP or pairing token. Older tokens require the gateway IP.")
if address is None:
    print("-", url.geturl())
else:
    host = f"[{address}]" if address.version == 6 else str(address)
    url = f"wss://{host}:{port}/bond" if port != 443 else f"wss://{host}/bond"
    print(address, url)
' "${2:-}" "$pairing_dir" "$role"); then
        exit 2
    fi
    unset pairing_token
    read -r gateway_ip gateway_url <<< "$gateway_pair"
    if [[ $role == pair-cdn ]]; then
        BOND_TOKEN_FILE="$pairing_dir/token" bash "$source_dir/install-service.sh" client-cdn "$gateway_url"
        exit
    fi
    openssl verify -partial_chain -trusted "$pairing_dir/ca.pem" \
        -verify_ip "$gateway_ip" "$pairing_dir/ca.pem" >/dev/null
    BOND_TOKEN_FILE="$pairing_dir/token" bash "$source_dir/install-service.sh" \
        client-masque "$gateway_url" "$pairing_dir/ca.pem"
    exit
fi
if [[ $role == gateway-ip && $# -eq 2 ]]; then
    gateway_ip=$(python3 -c 'import ipaddress,sys; print(ipaddress.IPv4Address(sys.argv[1]))' "$2") || exit 2
    temporary_tls=$(mktemp -d)
    trap 'rm -rf -- "$temporary_tls"' EXIT
    gateway_dir=/etc/aether-bond/gateway$suffix
    if [[ -r $gateway_dir/gateway-cert.pem && -r $gateway_dir/gateway-key.pem ]] &&
        openssl verify -partial_chain -trusted "$gateway_dir/gateway-cert.pem" \
            -verify_ip "$gateway_ip" "$gateway_dir/gateway-cert.pem" >/dev/null 2>&1; then
        cp -- "$gateway_dir/gateway-cert.pem" "$temporary_tls/cert.pem"
        cp -- "$gateway_dir/gateway-key.pem" "$temporary_tls/key.pem"
    else
        openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 365 \
            -subj "/CN=$gateway_ip" -addext "subjectAltName=IP:$gateway_ip" \
            -keyout "$temporary_tls/key.pem" -out "$temporary_tls/cert.pem"
    fi
    if [[ ! -s $gateway_dir/token && -z ${BOND_TOKEN_FILE:-} ]]; then
        openssl rand -hex 32 > "$temporary_tls/token"
        export BOND_TOKEN_FILE="$temporary_tls/token"
    fi
    bash "$source_dir/install-service.sh" gateway "$temporary_tls/cert.pem" "$temporary_tls/key.pem"
    printf '%s\n' "$gateway_ip" > "$gateway_dir/gateway-ip"
    exit
fi
cert= key= ca= endpoints= capabilities= warp_mode= aether_binary=
wss_url_pattern='^wss://(\[[A-Fa-f0-9:]+\](:[0-9]+)?|[A-Za-z0-9.:-]+)/[A-Za-z0-9/_-]+$'
case "$role" in
    gateway)
        if [[ $# -eq 2 && $2 == --behind-proxy ]]; then
            listen_port=8443
            args='gateway --max-paths 500'
        elif [[ $# -eq 3 && -r $2 && -r $3 ]]; then
            listen_port=${listen_override:-443}
            cert=$2
            key=$3
            openssl x509 -in "$cert" -noout -checkend 0
            cert_key=$(openssl x509 -in "$cert" -pubkey -noout)
            private_key=$(openssl pkey -in "$key" -passin pass: -pubout)
            if [[ $cert_key != "$private_key" ]]; then
                echo "The TLS certificate and key do not match." >&2
                exit 1
            fi
            capabilities=$'AmbientCapabilities=CAP_NET_BIND_SERVICE\nCapabilityBoundingSet=CAP_NET_BIND_SERVICE'
            args="gateway --bind 0.0.0.0 --port $listen_port --cert %d/gateway-cert --key %d/gateway-key --max-paths 500"
        else
            usage
            exit 2
        fi
        ;;
    client|client-masque|client-wireguard|client-cdn)
        original_role=$role
        case "$role" in
            client-masque) warp_mode=masque ;;
            client-wireguard) warp_mode=wireguard ;;
        esac
        role=client
        if (( $# < 2 || $# > 4 )) || [[ ! $2 =~ $wss_url_pattern ]]; then
            usage
            exit 2
        fi
        listen_port=${listen_override:-1080}
        args="client --url $2 --socks-port $listen_port --max-paths 500"
        if [[ $original_role == client-cdn ]]; then
            args="client --url $2 --socks-port $listen_port --max-paths 16 --probe-rate 1 --cdn-only"
        fi
        if [[ -n ${3:-} && $3 != - ]]; then
            openssl x509 -in "$3" -noout
            ca=$3
            args+=' --ca-file %d/gateway-ca'
        fi
        if [[ -n ${4:-} ]]; then
            test -r "$4"
            endpoints=$4
        fi
        if [[ -n $warp_mode ]]; then
            aether_binary=${XUI_AETHER_BINARY:-/usr/local/x-ui/bin/aether}
            if [[ ! -x $aether_binary ]]; then
                echo "Aether core not found. Set XUI_AETHER_BINARY to the executable from your x-ui Aether installation." >&2
                exit 1
            fi
            args+=" --aether-bin /opt/aether-bond/client$suffix/aether --aether-mode $warp_mode --aether-state /var/lib/aether-bond-client$suffix"
        fi
        ;;
    *)
        usage
        exit 2
        ;;
esac

private_dir="/etc/aether-bond/$role$suffix"
service_dir="/opt/aether-bond/$role$suffix"
unit="aether-bond-$role$suffix.service"
credentials="LoadCredential=bond-token:$private_dir/token"
listeners=$(ss -Hltnp "sport = :$listen_port")
main_pid=$(systemctl show -p MainPID --value "$unit" 2>/dev/null || true)
if [[ -n $listeners && ( -z $main_pid || $main_pid == 0 || $listeners != *"pid=$main_pid,"* ) ]]; then
    echo "TCP $listen_port is occupied by another service." >&2
    exit 1
fi
python3 -c 'import sys; raise SystemExit(sys.version_info < (3, 11))' || {
    echo "Python 3.11 or later is required." >&2
    exit 1
}

install -d -m 0700 "$private_dir"
install -d -m 0755 "$service_dir"
printf '%s\n' "$listen_port" > "$private_dir/port"
if [[ -n ${BOND_TOKEN_FILE:-} || ! -s $private_dir/token ]]; then
    if [[ -n ${BOND_TOKEN_FILE:-} ]]; then
        token=$(<"$BOND_TOKEN_FILE")
    else
        read -rsp 'Bond token: ' token </dev/tty
        echo >&2
    fi
    if [[ ! $token =~ ^[A-Za-z0-9_-]{32,}$ ]]; then
        echo "The token must contain at least 32 URL-safe characters." >&2
        exit 2
    fi
    printf '%s\n' "$token" > "$private_dir/token"
    chmod 0600 "$private_dir/token"
    unset token
fi

if [[ -n $cert ]]; then
    install -m 0600 "$cert" "$private_dir/gateway-cert.pem"
    install -m 0600 "$key" "$private_dir/gateway-key.pem"
    credentials+=$'\n'"LoadCredential=gateway-cert:$private_dir/gateway-cert.pem"
    credentials+=$'\n'"LoadCredential=gateway-key:$private_dir/gateway-key.pem"
fi
if [[ -n $ca ]]; then
    install -m 0600 "$ca" "$private_dir/gateway-ca.pem"
    credentials+=$'\n'"LoadCredential=gateway-ca:$private_dir/gateway-ca.pem"
fi
if [[ -n $warp_mode ]]; then
    peer_file="$service_dir/peers-$warp_mode.txt"
    if [[ -n $endpoints ]]; then
        install -m 0644 "$endpoints" "$peer_file"
    elif [[ ! -s $peer_file ]]; then
        install -m 0644 "$source_dir/peers-$warp_mode.txt" "$peer_file"
    fi
    install -m 0755 "$aether_binary" "$service_dir/aether"
    args+=" --endpoints $peer_file --probe-rate 4"
elif [[ -n $endpoints ]]; then
    install -m 0644 "$endpoints" "$service_dir/endpoints.txt"
    args+=" --endpoints $service_dir/endpoints.txt --probe-rate 50"
fi
install -m 0644 "$source_dir/bond.py" "$source_dir/aether_transport.py" "$source_dir/requirements.txt" "$service_dir/"
(
    umask 022
    python3 -m venv "$service_dir/.venv"
    "$service_dir/.venv/bin/python" -m pip install -r "$service_dir/requirements.txt"
)

cat > "/etc/systemd/system/$unit" <<EOF
[Unit]
Description=Aether Bond ($role)
Wants=network-online.target
After=network-online.target
StartLimitIntervalSec=0

[Service]
Type=exec
DynamicUser=yes
StateDirectory=aether-bond-$role$suffix
StateDirectoryMode=0700
WorkingDirectory=$service_dir
$credentials
$capabilities
ExecStart=$service_dir/.venv/bin/python -u $service_dir/bond.py $args
Restart=on-failure
RestartSec=3
LimitNOFILE=16384
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes

[Install]
WantedBy=multi-user.target
EOF
chmod 0644 "/etc/systemd/system/$unit"

systemctl daemon-reload
systemctl enable "$unit"
systemctl restart "$unit"
for ((attempt=0; attempt<30; attempt++)); do
    if systemctl is-active --quiet "$unit" &&
        [[ -n $(ss -Hltnp "sport = :$listen_port" | grep -F "pid=$(systemctl show -p MainPID --value "$unit"),") ]]; then
        echo "$unit is active and listening on TCP $listen_port."
        exit 0
    fi
    sleep 0.3
done
echo "The service did not begin listening. Inspect: sudo journalctl -u $unit -n 40 --no-pager" >&2
exit 1
