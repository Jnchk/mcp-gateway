# Rust workspace

Production `mcp-gateway` implementation on Linux, plus the shared management API client and GUI.

```
rust/
  Cargo.toml
  gateway-api/    # typed DTOs + client for docs/02_management_api.md (shared with the GUI)
  gateway-gui/    # egui/eframe desktop app
  gateway-core/   # config, registry, session adapters, MCP tools, upload, management API/hot reload
  mcp-gateway/    # gateway binary (MCP over stdio and Streamable HTTP, management listener)
```

The gateway binary in `mcp-gateway` is the production implementation. The previous Go gateway has been
retired; there is no compatibility fallback for old Go-only fields (`upload_url`, `status_token`).

## Build and test

Linux build prerequisite for upstream HTTPS (native-tls/OpenSSL):
`pkg-config` and `libssl-dev` (runtime `libssl`).

```bash
cd rust
cargo check --workspace
cargo test --workspace
cargo build --release -p mcp-gateway
```

Run the gateway:

```bash
cargo run -p mcp-gateway -- --config ~/.config/mcp-gateway/config.json
cargo run -p mcp-gateway -- --config ~/.config/mcp-gateway/config.json --stdio
```

`cargo test --workspace` includes:

- `gateway-core` unit tests: config validation/env expansion, registry single-flight/backoff/idle,
  catalog budget, management plane hot reload/CRUD/SSE, upload store/resolver modes.
- `gateway-core/tests/https_native_tls.rs`: self-signed HTTPS upstream via native-tls.
- `mcp-gateway/tests/functional.rs`: real gateway binary over stdio + HTTP, management API/hot
  reload/SSE, and all upload modes with fake upstreams.

Run the GUI:

```bash
cargo run -p gateway-gui
```

Environment for the GUI:

- `MCP_GATEWAY_MANAGEMENT_URL` (default `http://127.0.0.1:8931`)
- `MCP_GATEWAY_ADMIN_TOKEN` (required; the management token, not the MCP token)
