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
