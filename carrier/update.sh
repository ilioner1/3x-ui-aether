#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$(realpath "$0")")"
dir=/usr/local/x-ui/bin/aether-auto
drop=/etc/systemd/system/x-ui.service.d/95-aether-auto.conf
[[ $EUID == 0 ]]
rollback() {
  if [[ -f "$drop" ]] && grep -qx '# xui-aether-auto-v1' "$drop"; then
    rm -- "$drop"
    systemctl daemon-reload
    systemctl restart x-ui
    systemctl is-active x-ui
  fi
}
if [[ ${1:-} == rollback ]]; then rollback; exit; fi
[[ $(uname -m) == x86_64 && -x /usr/local/x-ui/bin/aether ]] || { echo 'Requires native x-ui with Aether on amd64'; exit 1; }
systemctl is-active --quiet x-ui
[[ ! -e "$drop" && ! -L "$drop" ]] || { echo 'Already installed or conflicting override'; exit 1; }
if systemctl show x-ui -p Environment --value | grep -q 'XUI_AETHER_BINARY='; then echo 'Existing binary override; refusing to replace'; exit 1; fi
sha256sum -c SHA256SUMS
install -d -m755 "$dir" "$(dirname "$drop")"
install -m755 aether "$dir/aether"
install -m755 update.sh "$dir/update.sh"
if [[ -d /usr/local/x-ui/bin/pt && ! -e "$dir/pt" ]]; then ln -s ../pt "$dir/pt"; fi
"$dir/aether" --help >/dev/null
tmp=$(mktemp)
trap 'rm -f -- "$tmp"' EXIT
cat > "$tmp" <<'EOF'
# xui-aether-auto-v1
[Service]
Environment=XUI_AETHER_BINARY=/usr/local/x-ui/bin/aether-auto/aether
Environment=XUI_MASQUE_AUTO=1
Environment=XUI_MASQUE_SNI=chatgpt.com
EOF
install -m644 "$tmp" "$drop"
if ! systemctl daemon-reload || ! systemctl restart x-ui || ! sleep 4 || ! systemctl is-active --quiet x-ui; then
  echo 'Service failed, rolling back'
  rollback
  exit 1
fi
echo "x-ui active; check tunnel validation. Undo: bash $dir/update.sh rollback"
