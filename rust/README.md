# Rust workspace

Shared Rust code for the management API client and the future GUI.

```
rust/
  Cargo.toml
  gateway-api/    # typed DTOs + client for docs/02_management_api.md (shared with the Rust gateway)
  gateway-gui/    # egui/eframe desktop app
  gateway-core/   # config parsing/validation and future registry/MCP/gateway logic
  mcp-gateway/    # Rust gateway binary (currently CLI/config shell)
```

The Go gateway in the repo root remains the production gateway. The Rust gateway crates are
developed directly in this workspace on `main` but are not deployed yet. Milestone 0 is config
parity (`gateway-core::config`); next are registry, the three MCP tools, management API/hot reload
and MCP stdio/HTTP transports, all validated by the same black-box contract tests.

## Build and test

Linux build prerequisite for upstream HTTPS (native-tls/OpenSSL):
`pkg-config` and `libssl-dev` (runtime `libssl`).

```bash
cd rust
cargo test --workspace
cargo run -p gateway-gui
```

Environment for the GUI:

- `MCP_GATEWAY_MANAGEMENT_URL` (default `http://127.0.0.1:8931`)
- `MCP_GATEWAY_ADMIN_TOKEN` (required; the management token, not the MCP token)
