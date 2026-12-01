# Rust panel migration preview

The migration preview runs on a private SQLite copy and has no service installer. The existing Go panel and its Xray and Aether services are required for live operation.

```sh
umask 077
./xui-rust-panel inspect-sqlite /etc/x-ui/x-ui.db
./xui-rust-panel stage-sqlite /etc/x-ui/x-ui.db ./x-ui-candidate.db
./xui-rust-panel serve-migration-preview ./x-ui-candidate.db ./frontend-dist
```

Staging verifies the new database against the same online SQLite backup it migrated. It refuses to overwrite an existing destination. The staged database contains customer records and credentials. Keep it private. The preview listens on a loopback port. The archive contains the compiled frontend from the same commit under `frontend-dist/`.

The staging command supports SQLite databases with the existing fork schema. It adds the restricted-owner account and session tables. The migration preview does not exercise production client changes, traffic accounting, subscription delivery, or Xray/Aether cutover.

## Stage an upgrade and validate the exported runtime configuration

```sh
umask 077
./xui-rust-panel stage-upgrade ./legacy.db ./xray ./exported-xray.json ./candidate
```

The candidate contains a verified SQLite snapshot and a byte-for-byte copy of the input Xray config. Xray validates that config before the candidate directory is published. An existing output directory is refused.

Run the supervisor in an isolated test environment with free inbound ports. Pass the same Xray and Aether binaries used by the deployment.

```sh
install -d -m 700 ./runtime
./xui-rust-panel run-xray ./xray ./aether ./candidate/aether-state ./runtime ./candidate/xray-source.json
```

To test an existing raw VLESS or Trojan subscription on the candidate database, set the original advertised hostname and visit the configured subscription path on the printed loopback address.

```sh
./xui-rust-panel serve-subscriptions-preview ./candidate/x-ui.db proxy.example.com
```

The subscription preview supports WebSocket, gRPC and HTTP Upgrade with standard TLS settings. Requests with unsupported subscription policies or transports return an HTTP error. The supervisor smoke test uses the previous panel release's Xray binary and a local SOCKS test sidecar.

## Reversible HTTP panel trial on Linux x86_64

Use this trial with the released systemd panel bound to `127.0.0.1` over HTTP. An existing TLS reverse proxy can continue to serve the original URL. Direct TLS and public Go listeners are outside the trial's scope.

From the verified and extracted archive, give the script the active SQLite path, actual Go web port and an unused loopback port. Replace the sample ports with yours.

```sh
sudo ./rust-trial.sh start /etc/x-ui/x-ui.db 2053 12053
```

The trial restarts Go on the unused port and starts the read-only Rust panel on the original port with a private SQLite snapshot. Xray, Aether and subscriptions still run under Go. Moving Go briefly restarts its managed services. Log in again to test the Rust panel. The original port is restored after 15 minutes or immediately with:

```sh
sudo /run/xui-rust-trial/rollback.sh rollback
```

The trial files and systemd override live in `/run`. A reboot clears them, and the original Go unit follows its existing boot settings.
