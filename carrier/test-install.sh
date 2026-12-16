#!/usr/bin/env bash
set -euo pipefail
d=$(mktemp -d)
cd "$(dirname "$0")"
cp SHA256SUMS LICENSE aether patch.py xui_auto.rs "$d/"
sed -e 's/\$EUID == 0/1 == 1/' -e "s|/usr/local/x-ui|$d/root|g;s|/etc/systemd/system|$d/system|g" update.sh > "$d/update.sh"
cd "$d"
sha256sum aether update.sh LICENSE patch.py xui_auto.rs > SHA256SUMS
mkdir -p root/bin/pt
ln -s "$PWD/aether" root/bin/aether
export TEST_ROOT="$d"
export PATH="$PWD:$PATH"
cat > systemctl <<'EOF'
#!/usr/bin/env bash
echo "$*" >> "$TEST_ROOT/actions"
if [[ $1 == restart && -f "$TEST_ROOT/fail" ]]; then rm "$TEST_ROOT/fail"; exit 1; fi
EOF
chmod +x systemctl aether
bash update.sh
file=system/x-ui.service.d/95-aether-auto.conf
grep -qx 'Environment=XUI_MASQUE_AUTO=1' "$file"
grep -qx 'Environment=XUI_MASQUE_SNI=chatgpt.com' "$file"
test -d root/bin/aether-auto/pt
bash root/bin/aether-auto/update.sh rollback
test ! -f "$file"
touch fail
if bash update.sh; then exit 1; fi
test ! -f "$file"
test "$(grep -c '^restart x-ui$' actions)" = 4
echo 'PASS install, rollback, simulated restart failure'
