# Cross-platform & TLS plan

Decision date: 2026-12-19. Status: **TLS switch implemented; other cross-platform items pending**.

## TLS decision: `reqwest-native-tls` (Option A)

Use rmcp's native-tls backend so TLS comes from the host OS:

| OS | TLS backend | Build/runtime requirement |
|---|---|---|
| Linux | OpenSSL | `pkg-config` + `libssl-dev` at build time; `libssl` at runtime |
| macOS | Apple Security Framework | none beyond Xcode command line tools |
| Windows | SChannel | none beyond MSVC build tools |

Planned rmcp feature set (replaces the current temporary HTTP-only config; do **not** enable
rmcp's `reqwest` feature, which pulls `rustls` + `aws-lc-rs` + `cmake`):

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
- Add an HTTPS upstream check (self-signed or test TLS server) once enabled.

Implemented:
- `rust/Cargo.toml` uses the feature set above.
- `pkg-config` + `libssl-dev` installed on this Linux build host.
- Verified `cargo tree -p gateway-core` has no `aws-lc*` / `cmake`; `openssl-sys` comes
  through `native-tls` / `hyper-tls` / `tokio-native-tls`.
- `rust/gateway-core/tests/https_native_tls.rs` starts a self-signed HTTPS MCP server, trusts its
  cert only in the test process via `SSL_CERT_FILE`, and verifies `session::connect`,
  `list_tools` and `call_tool` over HTTPS (Linux only; macOS/Windows rely on their system trust
  stores and need their own CI coverage).

Rejected alternatives:
- `rustls + ring`: easiest cross-compile/no system deps, but not system OpenSSL on Linux.
- system native-tls via openssl vendored: longer builds, avoid unless required.

## Cross-platform gaps (as of this decision)

### Go gateway
- Code cross-compiles cleanly: verified `GOOS=windows GOARCH=amd64 go build/vet ./...` and
  `GOOS=darwin GOARCH=arm64 go build/vet ./...`.
- Remaining:
  - `deploy/` is systemd-only (Linux); need Windows service / macOS launchd or GUI-managed sidecar docs.
  - `scripts/functional.sh` and docs are bash/Linux-centric.
  - Windows: file mode `0600` checks in tests, `os.Rename` replace behavior, env-file syntax, config
    path documentation.
  - CI matrix has only Ubuntu; add windows-latest / macos-latest build+test.
  - `skills/mcp-upload` config path defaults to `~/.config`; needs platform config dir on Windows.

### Rust gateway (`rust/gateway-core`, `rust/mcp-gateway`)
- No Unix-only code currently; Tokio + rmcp handle stdio child cleanup per platform.
- Remaining:
  - ~~TLS feature switch above~~ — implemented (`reqwest-native-tls`, Linux HTTPS test passing).
  - `mcp-gateway/src/main.rs` config default path uses only `HOME`/`XDG_CONFIG_HOME`; use a
    platform config-dir crate aligned with Go's `os.UserConfigDir` (`%AppData%` on Windows,
    `~/Library/Application Support` on macOS, `~/.config` on Linux).
  - Signal handling for Ctrl-C/SIGTERM when transports are wired.
  - Functional gaps independent of OS: MCP transports (stdio/HTTP server), management API,
    hot reload/SSE, upload.
  - Tests currently run on Linux only.

### Rust GUI (`rust/gateway-gui`, `rust/gateway-api`)
- eframe/winit target deps for Windows/macOS already resolve; not built/tested there yet.
- Add eframe feature `wayland` (currently only `x11`) for native Wayland Linux.
- Config/token currently env-only; needs cross-platform settings UI and per-OS token storage plan
  (Windows Credential Manager, macOS Keychain, Linux file/keyring later).
- Packaging not started: Windows installer, macOS `.app`, Linux binary/desktop entry.
- `gateway-api` uses `ureq`; management API is local loopback HTTP, so TLS there is not required.

## Resume checklist

1. Switch rmcp to `reqwest-native-tls`; verify `cargo tree` has no `aws-lc*`/`cmake`; document Linux
   `pkg-config libssl-dev` requirement; add HTTPS upstream test.
2. Platform config dir for `mcp-gateway` (Rust) and GUI settings.
3. GUI `wayland` feature; CI matrix: Rust `cargo check/test` on Linux/macOS/Windows (headless GUI
   check where possible), Go build/test on all three.
4. Go cross-platform test fixes (Windows permissions/rename) and deploy docs (Windows service,
   launchd, or GUI sidecar).
5. Continue Rust gateway functional milestones from `PROGRESS.md`.

## Status note

Stage 2 Rust changes and the Go/Rust upload rework were committed and pushed
(`3b63630`, `52e3d11`). The TLS switch (`reqwest-native-tls`), Linux build prerequisites, HTTPS test
and this plan document are committed together; the remaining checklist items above are still
pending.
