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

## Run the Rust panel, subscriptions and runtime together

This Linux test mode serves the read-only panel and supported raw subscriptions on separate loopback ports. Its Rust supervisor starts Xray and the Aether sidecars from the same staged SQLite database. Keep the Go installation on its normal ports and use a test snapshot configured with distinct test inbound ports, or run on a separate machine. This mode does not support a production service replacement, full subscription format parity or live traffic accounting.

```sh
umask 077
install -d -m 700 ./runtime ./aether-state
./xui-rust-panel serve-integrated ./candidate/x-ui.db ./frontend-dist proxy.example.com \
  18080 18081 /path/to/xray /path/to/aether ./aether-state ./runtime
```

The two HTTP listeners become ready after Xray and all configured Aether sidecars start. Send `SIGHUP` to validate and reload Xray configuration from SQLite. If the new generation fails to start, the supervisor attempts to restore the previous runtime configuration. Stop the Rust process to shut down both HTTP listeners and all child processes. Recreate the test instance to change HTTP paths or ports.

## Create a restricted owner on the staged SQLite copy

```sh
./xui-rust-panel create-restricted-owner ./x-ui-candidate.db office office-owner
./xui-rust-panel serve-migration-preview ./x-ui-candidate.db ./frontend-dist
```

The first command prints a generated password once. Save it privately. Use it with a JSON POST containing `username` and `password` to `<panel-base-path>/restricted/api/login/office`. The response contains a token to send in an `Authorization: Bearer` header for the restricted API. A restricted owner can manage delegated admins and their quotas. Reading and modifying Xray routing, inbounds and outbounds require the master session. The restricted session cannot list, issue or enable panel API keys.

This preview has an API login. There is no separate browser login page for the restricted role. Account creation is persisted on the staged database. Each migration-preview instance makes its own copy for API changes.

## Native Rust core preview

The Linux archive includes `xui-core`. Supply its absolute path in the Xray binary position of `check-xray-from-sqlite` or `serve-integrated` for a staged database. The supervisor still starts the configured Aether binary separately and converts Aether tags to local SOCKS destinations. The native executable runs independently of Go.

```sh
./xui-rust-panel check-xray-from-sqlite ./candidate/x-ui.db "$PWD/xui-core"
./xui-core run -test -c /path/to/rendered.json
```

The initial TCP implementation accepts VLESS with UUIDs and empty flow, Trojan, and loopback HTTP CONNECT, SOCKS5 CONNECT or mixed listeners. TLS uses a PEM certificate chain and private key. WebSocket supports a single configured path. The first outbound is the default. Field rules select an outbound by inboundTag. Outbound choices are freedom, blackhole and one unauthenticated SOCKS5 server per tag. Failed proxy connections terminate the flow. A failed validation should be investigated before changing any runtime.

The current renderer rejects many deployed configurations, including delegated billing and multi-node state. The native parser rejects unsupported routing selectors, the Xray management API, advanced transports, UDP, Reality, Vision, VMess and encrypted VLESS. Traffic lookups reflect counters stored in SQLite. Live quota accounting and a production migration still require work. Keep this build on a staged copy.

CI runs the same supervisor test with both cores, using a local Aether stand-in. The native test includes an independent Xray client, a loopback echo server, a generated test certificate, invalid credentials, an unreachable SOCKS endpoint and 24 local SOCKS responders with distinct markers. Testing real upstream MASQUE and Psiphon sessions requires a separate environment.
