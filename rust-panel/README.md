# Sanaei native Rust panel and core · Linux x86_64

This branch is a partial replacement for the fork. Keep the running Go deployment and original database intact. Use an isolated host with a copy of the SQLite database, available inbound ports and appropriate certificates. The copy diverges after the first write. Do not serve the same users from two independently metered copies.

## Native package

Extract the Actions artifact first. In its directory, run as an unprivileged user with a private, writable directory and a staged copy of the source DB. Replace proxy.example.org with the public address advertised to subscribers.

```sh
set -eu
umask 077
sha256sum -c SHA256SUMS
tar -xzf xui-native-linux-x86_64.tar.gz
./xui-rust-panel inspect-sqlite ./source.db
./xui-rust-panel stage-sqlite ./source.db ./candidate.db
./xui-rust-panel check-xray-from-sqlite ./candidate.db "$PWD/xui-core"
install -d -m 700 runtime aether-state
./xui-rust-panel serve-native "$PWD/candidate.db" - proxy.example.org 18080 18081 \
  "$PWD/xui-core" "$PWD/aether" "$PWD/aether-state" "$PWD/runtime"
```

Use SQLite online backup or stage-sqlite against the original before moving the database. Copying an open DB alone can lose WAL changes. Staging refuses to overwrite existing data. Run only the final command for subsequent starts. The dash selects the compiled Persian interface. Open the original webBasePath on 127.0.0.1:18080, using the original master login. Use SSH local forwarding for remote administration. The subscription listener uses 127.0.0.1:18081 and the original subPath. Use a TLS reverse proxy before exposing subscriptions. Treat subscription URLs and runtime files as secrets.

The native archive includes Aether, its optional Psiphon helper and notices from the checksum-verified previous release. The optional psiphon-tunnel-core is a separate Go executable. It contains no Go Xray, npm modules or frontend bundle. Use the Aether form to add a new tag and assign an inbound without an existing rule. The operation writes both entries together. Each configured Aether tag is mapped to a local SOCKS listener. Sidecar tests use local fakes and do not prove external connectivity.

## Optional systemd service on an isolated host

After the foreground check, exit with Ctrl+C. The example assumes unprivileged access to configured certs and no Aether state in use. If Aether is configured, install its executable under /opt/xui-native/aether and migrate its private state into the service account's aether-state directory before starting. Run once as root, in the extracted directory.

```sh
set -eu
umask 077
useradd --system --home-dir /var/lib/xui-native --shell /usr/sbin/nologin xui-native
install -d -m 755 /opt/xui-native
install -m 755 xui-core xui-rust-panel aether /opt/xui-native/
cp -a pt aether-licenses LICENSE /opt/xui-native/
install -d -m 700 -o xui-native -g xui-native /var/lib/xui-native /var/lib/xui-native/aether-state
test ! -e /var/lib/xui-native/candidate.db
./xui-rust-panel stage-sqlite ./candidate.db /var/lib/xui-native/candidate.db
chown xui-native:xui-native /var/lib/xui-native/candidate.db
printf '%s\n' 'SHARE_HOST=proxy.example.org' > /etc/xui-native.conf
install -m 644 xui-native.service /etc/systemd/system/
systemctl daemon-reload
systemctl enable --now xui-native
systemctl status xui-native --no-pager
```

To withdraw this instance run `systemctl disable --now xui-native`. This leaves the database intact and does not merge changes into the original installation. Inspect logs with `journalctl -u xui-native -n 80`. Never publish customer data or tokens in bug reports.

## Coverage

* Rust-rendered Persian login, customer management, inbound creation and template editing. Managed writes validate the rendered configuration and trigger a supervisor reload. Reload can interrupt existing connections. A failed start can leave the stored configuration different from the running generation.
* TCP VLESS with empty flow, fixed-target VLESS UDP (direct or SOCKS5 UDP ASSOCIATE), Trojan, classic Shadowsocks AEAD TCP, loopback HTTP CONNECT, SOCKS5 CONNECT and mixed. Transport coverage includes TCP, standard TLS with PEM files, WebSocket, HTTPUpgrade, gRPC and XHTTP stream-one, packet-up and stream-up over TLS/H2 or QUIC/H3, plus plain HTTP packet-up. See tests/core_smoke.py for the exact combinations.
* Default outbound and inboundTag rules, freedom, blackhole and single SOCKS5 server per outbound. Managed usage charges the customer, inbound and linked reseller ledgers in one SQLite transaction, checks group grants and rejects exhausted accounts. Managed usage checks the local DB before forwarding. A failed downstream write can leave reserved bytes counted. Existing Go gRPC administration is not served.
* Raw subscription links follow subEncrypt. For supported VLESS and Trojan links append ?format=json for an array of Xray profiles or ?format=clash for a JSON object containing a proxies list. These are explicit exports with a limited transport matrix, not legacy auto-detection. Unsupported combinations fail rather than silently dropping options.
* VMess AEAD, VLESS REALITY and Vision are handled by an in-process Rust adapter built from cfal/shoes (MIT, see LICENSE-shoes). TCP only for these transports. The per-listener admission limits are 256 VMess or 4096 VLESS profiles on these handlers. Configure one common flow per listener. Each handshake carries its selected account index through the same task into the quota meter. REALITY uses the explicitly configured TLS target (hostname and port, IP literals are rejected) for its handshake. Proxy traffic still goes through the panel's outbound and quota checks. Unsupported configurations are rejected. Missing native parity includes multiplexed UDP, QUIC, other XHTTP modes, full routing, multi-node and full reseller administration, full legacy UI and bot APIs. Restricted owners have a separate API. No production cutover or automated reverse migration is included.
* CI uses the released Go panel and Xray as interoperability fixtures. It exercises SQLite staging, browser form operations, hard quota enforcement, round trips and 24 distinct local test exits. It does not measure production throughput or guarantee compatibility with a particular deployment.

## Build

On Linux with stable Rust, Go for the optional external Psiphon build only, git, cmake and a C toolchain, run `bash prepare-protocols.sh` first. The script fetches the exact revision and copies the panel adapter to the ignored vendor directory. Then run `cargo test --all-targets` and `cargo build --release` in rust-panel. The native binaries are under target/release. The separate preview artifact includes the legacy web assets.

### Native XHTTP and datagrams

Use network xhttp with xhttpSettings.path, optional host and mode (auto, packet-up, stream-up or stream-one). Sessions are scoped to one listener. Standard path-based session and sequence IDs only. No custom placement, external downloadSettings or padding overrides. Raw and JSON subscriptions preserve these settings. Clash export rejects this transport.

To enable HTTP/3, configure TLS with alpn ["h3","h2"] and allow both UDP and TCP on that port. A client with ["h3"] forces QUIC. This does not implement the deprecated standalone network "quic". Test both paths before changing production.

VLESS with empty flow accepts command 2 and the UDP subset of command 3 (XUDP). Up to 16 session IDs and 16 simultaneous destination associations per connection, 120 second idle expiry. Global IDs are parsed but never reused across connections. No TCP mux or cross-connection migration. The same outbound policy, quota checks and UDP ASSOCIATE requirements apply as for fixed-target UDP. A SOCKS endpoint must support UDP. No automatic direct fallback.

The CI echo benchmark measures 256 local VLESS transfers at 32 workers. It does not measure WAN, WARP or sustained production load.
