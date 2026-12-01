#!/usr/bin/env bash
set -Eeuo pipefail
umask 077

state=/run/xui-rust-trial
dropin_dir=/run/systemd/system/x-ui.service.d
dropin=$dropin_dir/90-xui-rust-trial.conf
trial=xui-rust-trial.service
rollback_timer=xui-rust-trial-rollback.timer

fail() { printf '%s\n' "$*" >&2; exit 1; }

[[ $EUID == 0 ]] || fail 'Run this command as root.'
exec 9>/run/xui-rust-trial.lock
flock -w 25 9 || fail 'Another trial command is running.'

health() {
    local url=$1
    for attempt in {1..25}; do
        if curl --noproxy '*' -fsS --max-time 1 "$url" 2>/dev/null |
            python3 -c 'import json,sys; x=json.load(sys.stdin); sys.exit(not (x.get("success") is True and isinstance(x.get("obj"),str) and x["obj"]))' 2>/dev/null; then
            return 0
        fi
        sleep 0.4
    done
    printf 'Panel health check failed for %s\n' "$url" >&2
    return 1
}

rollback() {
    [[ -f $state/original-url ]] || { printf 'No active Rust trial.\n'; return 0; }
    local url
    url=$(cat "$state/original-url")
    systemctl stop "$trial" 2>/dev/null || true
    if [[ -f $dropin ]]; then
        rm -- "$dropin" || return 1
        systemctl daemon-reload || return 1
        systemctl restart x-ui.service || return 1
    elif ! health "$url"; then
        systemctl restart x-ui.service || return 1
    fi
    health "$url" || return 1
    systemctl stop "$rollback_timer" 2>/dev/null || true
    # Keep the running rollback helper intact until it exits. /run clears at reboot.
    rm -f -- "$state/original-url" "$state/go.env" "$state/panel.db"         "$state/panel.db-wal" "$state/panel.db-shm" "$state/xui-rust-panel"
    printf 'Restored and checked the original Go panel.\n'
}

start_trial() {
    local database=${1:-/etc/x-ui/x-ui.db} original=${2:-} fallback=${3:-}
    local package base original_url fallback_url
    [[ $(uname -m) == x86_64 ]] || fail 'This package requires Linux x86_64.'
    for port in "$original" "$fallback"; do
        [[ $port =~ ^[1-9][0-9]{0,4}$ ]] && (( port <= 65535 )) ||
            fail 'Provide the original and an unused fallback port.'
    done
    [[ $original != "$fallback" ]] || fail 'Use different original and fallback ports.'
    [[ ! -e $dropin && ! -e $state/original-url ]] || fail 'An existing trial must be rolled back first.'
    systemctl is-active --quiet x-ui.service || fail 'x-ui.service must already be running.'
    package=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
    [[ -x $package/xui-rust-panel && -f $package/frontend-dist/index.html ]] ||
        fail 'Keep this script beside the Rust binary and frontend from the archive.'
    base=$(python3 - "$database" "$original" "$fallback" <<'PY'
import re
import socket
import sqlite3
import sys
from pathlib import Path
database, _, fallback = sys.argv[1:]
db = Path(database).resolve(strict=True)
with sqlite3.connect(db.as_uri() + "?mode=ro", uri=True) as conn:
    settings = {}
    for key, value in conn.execute(
        "SELECT key,value FROM settings WHERE key IN "
        "('webListen','webBasePath','webCertFile','webKeyFile') ORDER BY id"
    ):
        settings.setdefault(key, value)
if settings.get("webListen") != "127.0.0.1" or settings.get("webCertFile") or settings.get("webKeyFile"):
    sys.exit("This trial requires an HTTP Go panel bound to 127.0.0.1. Keep TLS on the existing reverse proxy.")
base = (settings.get("webBasePath") or "/").strip("/")
if base and not all(re.fullmatch(r"[a-zA-Z0-9_.~-]+", part) and part not in (".", "..") for part in base.split("/")):
    sys.exit("Unsupported panel base path.")
with socket.socket() as sock:
    try:
        sock.bind(("127.0.0.1", int(fallback)))
    except OSError as exc:
        sys.exit(f"Fallback port unavailable: {exc}")
print("/" + base + "/" if base else "/")
PY
)
    original_url="http://127.0.0.1:$original${base}csrf-token"
    fallback_url="http://127.0.0.1:$fallback${base}csrf-token"
    health "$original_url" || fail 'The original Go panel did not answer at the supplied port and saved path.'

    install -d -m 700 -- "$state"
    rm -f -- "$state/panel.db" "$state/panel.db-wal" "$state/panel.db-shm"
    install -m 700 -- "$package/rust-trial.sh" "$state/rollback.sh"
    install -m 700 -- "$package/xui-rust-panel" "$state/xui-rust-panel"
    install -d -m 700 -- "$state/frontend-dist"
    cp -a -- "$package/frontend-dist/." "$state/frontend-dist/"
    "$state/xui-rust-panel" stage-sqlite "$database" "$state/panel.db"
    printf 'XUI_PORT=%s\n' "$fallback" >"$state/go.env"
    printf '%s\n' "$original_url" >"$state/original-url"
    trap 'code=$?; trap - EXIT; if (( code != 0 )); then rollback || printf "Automatic recovery failed. Run %s rollback again.\n" "$state/rollback.sh" >&2; fi; exit "$code"' EXIT
    trap 'exit 1' HUP INT TERM
    systemd-run --quiet --unit=xui-rust-trial-rollback --on-active=15min         "$state/rollback.sh" rollback
    install -d -- "$dropin_dir"
    printf '[Service]\nEnvironmentFile=%s/go.env\n' "$state" >"$dropin"
    systemctl daemon-reload
    systemctl restart x-ui.service
    health "$fallback_url"
    systemd-run --quiet --unit="$trial" --service-type=exec         --property=NoNewPrivileges=yes --property=ProtectSystem=strict         --property=ProtectHome=yes --property=CapabilityBoundingSet=         "$state/xui-rust-panel" serve-preview-on-loopback "$state/panel.db" "$state/frontend-dist" "$original"
    health "$original_url"
    systemctl is-active --quiet "$trial"
    trap - EXIT HUP INT TERM
    printf 'The Rust preview is serving the original HTTP panel port for 15 minutes.\n'
    printf 'Roll back now with: sudo %s rollback\n' "$state/rollback.sh"
}

case ${1:-} in
    start) shift; start_trial "$@" ;;
    rollback) rollback ;;
    *) fail 'Usage: sudo bash rust-trial.sh start <sqlite-path> <original-port> <unused-port> | rollback' ;;
esac
