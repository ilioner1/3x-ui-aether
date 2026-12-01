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
