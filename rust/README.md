# Rust workspace

Shared Rust code for the management API client and the future GUI.

```
rust/
  Cargo.toml
  gateway-api/    # typed DTOs + client for docs/02_management_api.md (shared with the Rust gateway)
  gateway-gui/    # egui/eframe desktop app
  gateway-core/   # config, registry, MCP tools, rmcp adapters, management API/hot reload
  mcp-gateway/    # Rust gateway binary (MCP over stdio and Streamable HTTP)
```

The Go gateway in the repo root remains the production gateway until the Rust gateway reaches
parity. The Rust gateway crates are developed directly in this workspace and validated by tests
against the same contract and Go behavior.

## Build and test

Linux build prerequisite for upstream HTTPS (native-tls/OpenSSL):
`pkg-config` and `libssl-dev` (runtime `libssl`).

```bash
cd rust
cargo test --workspace
cargo run -p mcp-gateway -- --config ~/.config/mcp-gateway/config.json --stdio
cargo run -p mcp-gateway -- --config ~/.config/mcp-gateway/config.json
cargo run -p gateway-gui
```

Environment for the GUI:

- `MCP_GATEWAY_MANAGEMENT_URL` (default `http://127.0.0.1:8931`)
- `MCP_GATEWAY_ADMIN_TOKEN` (required; the management token, not the MCP token)
