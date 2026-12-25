# Cross-platform & TLS plan

Decision updated: 2026-12-24. Status: **Linux production uses rustls + ring with a static musl
binary; cross-platform items pending**. The earlier native-tls decision (2026-12-19) is superseded.

## TLS decision: rustls + ring + musl static (Linux)

TLS is implemented in Rust with `rustls` **0.23** and the **ring** crypto provider. Linux production
binaries are statically linked against musl, so there is no OpenSSL/`libssl` runtime dependency.

Workspace feature set (do **not** enable rmcp's `reqwest` feature, which pulls
`rustls` + `aws-lc-rs` + `cmake`):

```toml
reqwest = { version = "0.13", default-features = false, features = ["json", "rustls-no-provider"] }
rmcp = { version = "3.16", default-features = false, features = [
  "base64",
  "client",
  "server",
  "transport-child-process",
  "transport-streamable-http-client-reqwest",
  "reqwest-tls-no-provider",
] }
rustls = { version = "0.23", default-features = false, features = ["ring", "std", "tls12", "logging"] }
```

Rules:
- No `aws-lc-rs` / `aws-lc-sys` / `cmake` and no `native-tls` / `openssl-sys` in the production
  dependency tree.
- `reqwest` uses `rustls-no-provider`, so no crypto provider is built in. The ring provider is
  installed once process-wide via `gateway_core::install_crypto_provider()` before any reqwest
  client is constructed (`mcp-gateway` starts with it; `session::connect` and
  `UploadResolver::new` also call it for library/test use).
- Certificate verification uses `rustls-platform-verifier` / the platform trust store. On Linux it
  reads system roots via `rustls-native-certs` and honors `SSL_CERT_FILE` / `SSL_CERT_DIR`; macOS
  and Windows use their OS trust stores.
- Plain `http://` local upstreams keep working; `https://` upstreams use rustls.

## Build (Linux static binary)

Prerequisites on Debian/Ubuntu:

```bash
rustup target add x86_64-unknown-linux-musl
sudo apt-get install -y musl-tools    # provides musl-gcc / x86_64-linux-musl-gcc for ring's C code
```

Build:

```bash
cargo build --release --target x86_64-unknown-linux-musl -p mcp-gateway
# output: target/x86_64-unknown-linux-musl/release/mcp-gateway
```

The release profile (`lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`) produces a stripped
static-pie ELF. Measured size on this host:

| Build | Size |
|---|---:|
| musl static + rustls + ring (current production) | 11,335,264 bytes ≈ **10.8 MiB** |
| glibc dynamic + native-tls/OpenSSL (old production) | 9,634,280 bytes ≈ **9.2 MiB** |
| glibc static + native-tls/OpenSSL (superseded experiment) | 18,008,984 bytes ≈ **17.2 MiB** |

The static musl build is larger than the old dynamic binary but is self-contained; it is much
smaller than statically linking OpenSSL.

## Tests

- `crates/gateway-core/tests/https_rustls.rs` runs a rustls HTTPS MCP test server with a test CA
  and leaf certificate, trusts the CA only in the test process via `SSL_CERT_FILE`, and verifies
  `session::connect`, `list_tools` and `call_tool` over HTTPS. The test server also uses rustls +
  ring; OpenSSL is not a dev-dependency.
- `cargo test --workspace` covers config, registry, MCP tools, management API/hot reload/SSE,
  upload modes, HTTPS, and functional stdio/HTTP runs.

Rejected / superseded alternatives:
- `native-tls` (system OpenSSL on Linux): smaller dynamic binary, but requires `libssl` at
  runtime; static OpenSSL is ~17.2 MiB.
- `rustls + aws-lc-rs`: pulls `aws-lc-rs` / `aws-lc-sys` and CMake; not used.
- `native-tls` with vendored OpenSSL for static builds: larger and slower to build.

## Production status (Linux)

- The Rust gateway (`crates/gateway-core`, `crates/mcp-gateway`) is the production implementation on
  `home-media`: static musl binary installed as `~/.me/bin/mcp-gateway` under
  `systemd --user mcp-gateway.service`.
- The pre-Rust Go gateway and its tests/scripts have been removed; there is no Go compatibility
  fallback (`upload_url`, `status_token`, legacy `GET /status` are gone).
- MCP stdio + Streamable HTTP servers, management API/hot reload/SSE, rustls HTTPS, and the fresh
  gateway-local upload implementation are covered by unit + functional tests.

## Cross-platform gaps

### Rust gateway (`crates/gateway-core`, `crates/mcp-gateway`)
- Platform config/cache paths are shared via `gateway-common::paths` (Linux XDG/`~/.config` &
  `~/.cache`, macOS `~/Library/Application Support` & `~/Library/Caches`, Windows `%APPDATA%` &
  `%LOCALAPPDATA%`), with unit tests for all three platforms.
- Cross-platform CI runs `cargo check/test --workspace` on Linux, macOS, and Windows (configured in
  `.github/workflows/ci.yml`), with the musl static build on Linux.
- Signal handling covers Ctrl-C/SIGTERM on Unix and Ctrl-C on non-Unix. User-session service
  templates are in `docs/04_platform_deployment.md` (`deploy/mcp-gateway.service`,
  `deploy/macos/com.mcp-gateway.plist`, `deploy/windows/*`); packaging/installers are still future
  work.

### Rust GUI (`crates/gateway-gui`, `crates/gateway-api`)
- eframe/winit target deps for Windows/macOS resolve and the GUI uses x11 + wayland on Linux; CI
  matrix checks/tests the workspace on Linux, macOS, and Windows (headless, no display launch).
- Management UI is implemented: status/reload, upstream CRUD + probe, raw config editor, SSE
  auto-refresh, and cross-platform settings (`gateway-common::paths::gui_settings_path`, 0600 on Unix,
  env overrides). Per-OS keychain storage for the admin token is still future hardening.
- Packaging not started: Windows installer, macOS `.app`, Linux binary/desktop entry.
- `gateway-api` uses `ureq`; management API is local loopback HTTP, so TLS there is not required.
  `gateway-core` only depends on `gateway-common`, not the HTTP client crate.

### Skills
- `skills/mcp-upload` client config path follows platform config dirs (Linux XDG/`~/.config`,
  macOS `~/Library/Application Support`, Windows `%APPDATA%`), with Python unit + functional
  upload tests in `skills/mcp-upload/tests/` run by CI.

## Resume checklist

1. First CI run on GitHub-hosted macOS/Windows (and musl Linux) to validate the configured matrix.
2. Optional hardening: OS keychain storage for the GUI admin token; GUI/installer packaging.

## Status note

The gateway uses rustls + ring with a static musl Linux binary; platform config/cache paths, the
full management GUI (status, upstream CRUD/probe, config editor, SSE, settings), cross-platform skill
client paths, deployment templates/docs, and a three-OS CI matrix are in place. The Go gateway has
been retired and the Rust binary is live on Linux. First macOS/Windows CI verification and optional
packaging/keychain hardening remain.
