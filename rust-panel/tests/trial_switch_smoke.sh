#!/usr/bin/env bash
set -Eeuo pipefail

legacy=$1
package=$2
root=$(mktemp -d)
unit=/run/systemd/system/x-ui.service
[[ ! -e $unit ]] || exit 1
cleanup() {
    "$package/rust-trial.sh" rollback || true
    systemctl stop x-ui.service || true
    rm -f -- "$unit"
    systemctl daemon-reload
    rm -rf -- "$root"
}
trap cleanup EXIT
mkdir "$root/db" "$root/log"
read -r old spare < <(python3 - <<'PY'
import socket
with socket.socket() as a, socket.socket() as b:
    a.bind(("127.0.0.1", 0))
    b.bind(("127.0.0.1", 0))
    print(a.getsockname()[1], b.getsockname()[1])
PY
)
export XUI_DB_FOLDER=$root/db XUI_BIN_FOLDER=${legacy%/*}/bin XUI_LOG_FOLDER=$root/log
"$legacy" setting -port "$old" -listenIP 127.0.0.1 -webBasePath /trial-fixture/
cat >"$unit" <<UNIT
[Service]
ExecStart=$legacy
WorkingDirectory=$root
Environment=XUI_DB_FOLDER=$XUI_DB_FOLDER
Environment=XUI_BIN_FOLDER=$XUI_BIN_FOLDER
Environment=XUI_LOG_FOLDER=$XUI_LOG_FOLDER
UNIT
systemctl daemon-reload
systemctl start x-ui.service
original=http://127.0.0.1:$old/trial-fixture/csrf-token
fallback=http://127.0.0.1:$spare/trial-fixture/csrf-token
for attempt in {1..25}; do
    if curl -fsS "$original" >/dev/null 2>&1; then break; fi
    sleep 0.4
done
"$package/rust-trial.sh" start "$XUI_DB_FOLDER/x-ui.db" "$old" "$spare"
curl -fsSD - -o /dev/null "$original" | grep -qi 'set-cookie: xui_rust_preview='
curl -fsS "$fallback" >/dev/null
systemctl is-active --quiet xui-rust-trial-rollback.timer
"$package/rust-trial.sh" rollback
! systemctl is-active --quiet xui-rust-trial.service
! systemctl is-active --quiet xui-rust-trial-rollback.timer
! test -e /run/systemd/system/x-ui.service.d/90-xui-rust-trial.conf
headers=$(curl -fsSD - -o /dev/null "$original")
! printf '%s\n' "$headers" | grep -qi 'set-cookie: xui_rust_preview='
"$package/rust-trial.sh" rollback
