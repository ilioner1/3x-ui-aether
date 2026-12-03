#!/usr/bin/env bash
set -Eeuo pipefail
umask 077
state=/etc/x-ui-restricted-owner
binary=/usr/local/x-ui/x-ui
unit=x-ui.service
[[ $EUID == 0 && $(uname -m) == x86_64 ]] || { echo 'Requires root on Linux amd64.' >&2; exit 1; }
install -d -m 700 "$state"
exec 9>"$state/lock"
flock -w 20 9
hash() { sha256sum "$1" | cut -d' ' -f1; }
restart_checked() {
 systemctl restart "$unit" || return 1
 sleep 2
 local pid
 pid=$(systemctl show -p MainPID --value "$unit") || return 1
 [[ $pid =~ ^[1-9][0-9]*$ && $binary -ef /proc/$pid/exe ]] && systemctl is-active --quiet "$unit"
}
restore() {
 [[ $(hash "$state/original") == ORIGINAL_HASH ]] || return 1
 install -m 755 "$state/original" "$tmp/panel"
 mv -fT "$tmp/panel" "$binary"
 restart_checked
}
tmp=$(mktemp -d "$(dirname "$binary")/.restricted-owner.XXXXXX")
trap 'rm -rf -- "$tmp"' EXIT
if [[ ${1:-} == rollback ]]; then
 [[ $(hash "$binary") == UPDATED_HASH || $(hash "$binary") == ORIGINAL_HASH ]] || { echo 'Panel changed since this update.' >&2; exit 1; }
 restore
 echo 'Original panel restored.'
 exit
fi
pid=$(systemctl show -p MainPID --value "$unit")
[[ $pid =~ ^[1-9][0-9]*$ && $binary -ef /proc/$pid/exe ]] || { echo 'Expected the active /usr/local/x-ui/x-ui service.' >&2; exit 1; }
if [[ $(hash "$binary") == UPDATED_HASH ]]; then
 echo "Already installed. Credentials: $state/login"; exit
fi
[[ $(hash "$binary") == ORIGINAL_HASH || $(hash "$binary") == PREVIOUS_HASH || $(hash "$binary") == VERSION_TWO_HASH || $(hash "$binary") == VERSION_THREE_HASH || $(hash "$binary") == VERSION_FOUR_HASH || $(hash "$binary") == VERSION_FIVE_HASH || $(hash "$binary") == VERSION_SIX_HASH || $(hash "$binary") == VERSION_SEVEN_HASH ]] || { echo 'This update requires the published v3.11.0-aether.16 amd64 binary.' >&2; exit 1; }
curl -fLSs --retry 3 https://github.com/ilioner1/3x-ui-aether/releases/download/v3.11.0-aether.16-owner.8/x-ui-linux-amd64.gz -o "$tmp/panel.gz"
gzip -dc "$tmp/panel.gz" >"$tmp/panel"
[[ $(hash "$tmp/panel") == UPDATED_HASH ]] || { echo 'New panel checksum mismatch.' >&2; exit 1; }
chmod 755 "$tmp/panel"
if [[ $(hash "$binary") == ORIGINAL_HASH ]]; then
 install -m 700 "$binary" "$state/original"
else
 [[ $(hash "$state/original") == ORIGINAL_HASH ]] || { echo 'Stable rollback backup missing or changed.' >&2; exit 1; }
fi
install -m 700 "$0" "$state/rollback.new"
mv -fT "$state/rollback.new" "$state/switch"
if [[ ! -s $state/login ]]; then
 openssl rand -hex 24 >"$state/login.new"
 mv -fT "$state/login.new" "$state/login"
fi
tr -d '\n' <"$state/login" | sha256sum | cut -d' ' -f1 >"$state/hash.new"
mv -fT "$state/hash.new" "$state/password.sha256"
mv -fT "$tmp/panel" "$binary"
if ! restart_checked; then
 echo 'New process did not stay active. Restoring original panel.' >&2
 restore
 exit 1
fi
echo "Installed. Append owner/ to the panel base URL."
echo "Username: owner"
echo "Read the generated password with: sudo cat $state/login"
echo "Rollback: sudo $state/switch rollback"
