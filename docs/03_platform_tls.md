# Cross-platform & TLS plan

Decision date: 2026-12-19. Updated: 2026-12-24. Status: **Linux production uses native-tls;
cross-platform items pending**.

## TLS decision: `reqwest-native-tls` (Option A)

Use rmcp's native-tls backend so TLS comes from the host OS:

| OS | TLS backend | Build/runtime requirement |
|---|---|---|
| Linux | OpenSSL | `pkg-config` + `libssl-dev` at build time; `libssl` at runtime |
| macOS | Apple Security Framework | none beyond Xcode command line tools |
| Windows | SChannel | none beyond MSVC build tools |

rmcp feature set (do **not** enable rmcp's `reqwest` feature, which pulls `rustls` + `aws-lc-rs` +
`cmake`):

```toml
rmcp = { version = "3.16", default-features = false, features = [
  "base64",
  "client",
  "server",
  "transport-child-process",
  "transport-streamable-http-client-reqwest",
  "reqwest-native-tls",
] }
```

Rules:
- No `aws-lc-rs` / `aws-lc-sys` / `cmake` in the dependency tree.
- Plain `http://` local upstreams keep working as before; `https://` upstreams use system TLS.

Implemented:
- `Cargo.toml` (workspace root) uses the feature set above.
- `pkg-config` + `libssl-dev` installed on this Linux build host; CI installs them on Ubuntu.
- Verified `cargo tree -p gateway-core` has no `aws-lc*` / `cmake`; `openssl-sys` comes
  through `native-tls` / `hyper-tls` / `tokio-native-tls`.
- `crates/gateway-core/tests/https_native_tls.rs` starts a self-signed HTTPS MCP server, trusts its
  cert only in the test process via `SSL_CERT_FILE`, and verifies `session::connect`,
  `list_tools` and `call_tool` over HTTPS (Linux only; macOS/Windows rely on their system trust
  stores and need their own CI coverage).

Rejected alternatives:
- `rustls + ring`: easiest cross-compile/no system deps, but not system OpenSSL on Linux.
- system native-tls via openssl vendored: longer builds, avoid unless required.

## Production status (Linux)

- The Rust gateway (`crates/gateway-core`, `crates/mcp-gateway`) is the production implementation on
  `home-media`: installed as `~/.me/bin/mcp-gateway` under `systemd --user mcp-gateway.service`.
- The pre-Rust Go gateway and its tests/scripts have been removed; there is no Go compatibility
  fallback (`upload_url`, `status_token`, legacy `GET /status` are gone).
- MCP stdio + Streamable HTTP servers, management API/hot reload/SSE, native TLS, and the fresh
  gateway-local upload implementation are covered by unit + functional tests.

## Cross-platform gaps

### Rust gateway (`crates/gateway-core`, `crates/mcp-gateway`)
- Tokio + rmcp handle stdio child cleanup per platform, but tests currently run on Linux only.
- `crates/mcp-gateway/src/main.rs` default config path uses only `HOME`/`XDG_CONFIG_HOME`; use a platform
  config-dir crate (`%AppData%` on Windows, `~/Library/Application Support` on macOS, `~/.config`
  on Linux). Upload cache already selects XDG/`~/.cache`, `~/Library/Caches` or `%LOCALAPPDATA%`.
- Signal handling covers Ctrl-C/SIGTERM on Unix and Ctrl-C on non-Unix; add Windows service / macOS
  launchd or GUI-managed sidecar docs.
- Deploy files (`deploy/mcp-gateway.service`) and docs are Linux/systemd-centric.
- CI runs only Ubuntu; add windows-latest / macos-latest Rust check+test (headless where needed).

### Rust GUI (`crates/gateway-gui`, `crates/gateway-api`)
- eframe/winit target deps for Windows/macOS already resolve; not built/tested there yet.
- Add eframe feature `wayland` (currently only `x11`) for native Wayland Linux.
- Config/token currently env-only; needs cross-platform settings UI and per-OS token storage plan
  (Windows Credential Manager, macOS Keychain, Linux file/keyring later).
- Packaging not started: Windows installer, macOS `.app`, Linux binary/desktop entry.
- `gateway-api` uses `ureq`; management API is local loopback HTTP, so TLS there is not required.
- GUI feature work still pending: event-stream updates, upstream CRUD, probe, reload, config editing.

### Skills
- `skills/mcp-upload` client config path defaults to `~/.config` (or `$XDG_CONFIG_HOME`); add
  platform config dir support on Windows/macOS.

## Resume checklist

1. Platform config dir for `mcp-gateway` (Rust) and `mcp-upload` client.
2. GUI `wayland` feature and remaining GUI features.
3. CI matrix: Rust `cargo check/test` on Linux/macOS/Windows; deployment docs for Windows/macOS.
4. Cross-platform tests (path/permission handling) where Linux-only behavior is assumed.

## Status note

Stages 1–3 of the Rust gateway (MCP transports, management API/hot reload/SSE, fresh upload
staging/resolution) are committed; the Go gateway has been retired and the Rust binary is live on
Linux. The remaining checklist items above are still pending.
