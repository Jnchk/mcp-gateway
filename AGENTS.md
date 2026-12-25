# AGENTS.md

Rust MCP gateway (`crates/`) fronting several upstream MCP servers. Design:
`docs/00_basic_design.md`; management API & hot reload: `docs/02_management_api.md`; TLS/cross-platform:
`docs/03_platform_tls.md`; deployment: `docs/04_platform_deployment.md`; usage: `README.md`.

## Commands

```bash
cargo check --workspace
cargo test --workspace
cargo build --release --target x86_64-unknown-linux-musl -p mcp-gateway
cargo fmt --all
```

- TLS is rustls + ring (no OpenSSL). Static Linux builds need
  `rustup target add x86_64-unknown-linux-musl` and `musl-tools`
  (`musl-gcc` / `x86_64-linux-musl-gcc` for ring's C code).
- `cargo test --workspace` includes unit tests with fake sessions/injected dialers and integration
  tests that start fake upstreams plus the real gateway binary on loopback ports.
- Focused tests: `cargo test -p gateway-core catalog_budget -v` (token-budget guard),
  `cargo test -p gateway-core concurrent_calls_share_one_connection -v` (single-flight),
  `cargo test -p mcp-gateway --test functional -- --nocapture` (live-style end-to-end checks).
- Rust toolchain lives in `~/.me/share/rust` (exported by `~/.me/bashrc`).
- CI runs `cargo check --workspace` and `cargo test --workspace` on Ubuntu, macOS, and Windows, the
  musl static build on Ubuntu, and `python3 -m unittest discover -s skills/mcp-upload/tests -v`.

## Deployment

`deploy/mcp-gateway.service` and `deploy/env.example` are the config that runs on this box.

```bash
install -Dm644 deploy/mcp-gateway.service ~/.config/systemd/user/mcp-gateway.service
install -Dm600 deploy/env.example ~/.config/mcp-gateway/env    # then fill the two tokens
cargo build --release --target x86_64-unknown-linux-musl -p mcp-gateway
install -Dm755 target/x86_64-unknown-linux-musl/release/mcp-gateway ~/.me/bin/mcp-gateway
systemctl --user daemon-reload && systemctl --user enable --now mcp-gateway
journalctl --user -u mcp-gateway -f
```

- `~/.config/mcp-gateway/config.json` (or the platform config dir: macOS
  `~/Library/Application Support/mcp-gateway`, Windows `%APPDATA%\mcp-gateway`) is never committed;
  it is the only place upstream URLs and allow lists live. `config.example.json` is the tracked
  template. The CLI `--config` flag overrides the default.
- `${NAME}` in config.json comes from the environment, and an unset name fails startup *with the
  name in the error*. Secrets belong in `~/.config/mcp-gateway/env`, not in the JSON.
- Rebuilding the binary does not touch the running process: `systemctl --user restart mcp-gateway` does.
- The unit sets `ProtectHome=read-only`; anything the gateway must write has to sit outside `%h`
  or be granted with `ReadWritePaths=`. Upload staging writes to the platform cache dir (on this
  host `%h/.cache/mcp-gateway/uploads`, granted in the unit); management API atomic config writes
  need `%h/.config/mcp-gateway` writable.
- Only `servers` hot-reloads. Changing listener/auth/timeout/upload settings sets `restart_required`
  and needs a service restart.

## MCP rules that are easy to break

- **stdout is the JSON-RPC wire under `--stdio`.** Logs go to stderr through `eprintln!`; never print
  to stdout.
- The gateway's catalog is three tools on purpose. `catalog_budget` fails above 1,536 bytes — if you
  add a tool or lengthen descriptions, you are removing the reason this project exists.
- `call_tool` arguments pass through unchanged except gateway upload resolution (`$gateway_upload`
  placeholders / bare `gwup_...` ids, resolved per upstream `upload` policy). Never mirror or retype
  an upstream schema in the gateway; upstreams we have not seen would break.
- Upstream results are opaque: text stays text, images stay images. Only `IsError` results get a
  `[server/tool]` prefix, and only results over 256 KiB (`RESULT_BUDGET`) are cut.
- HTTP upstreams need the configured `headers` on **every** request. `session::connect` injects them
  into the reqwest client as default headers; dropping them reproduces the "initialize:
  Unauthorized" bug.
- TLS uses rustls + ring: `rmcp` must stay on `reqwest-tls-no-provider`, `reqwest` on
  `rustls-no-provider`, and the ring provider must be installed once via
  `gateway_core::install_crypto_provider()` before building any reqwest client. Never enable
  rmcp's `reqwest` feature (it pulls `aws-lc-rs` + `cmake`).

## Registry invariants

- At most one session per upstream; concurrent connects are single-flight so callers share one
  attempt.
- `inflight` counts callers holding a session; the sweeper only closes when it is zero. Do not close
  a session outside that check. A per-upstream `idle_timeout` overrides the global one.
- Any transport error from `CallTool` is treated as a session error (tool errors come back as
  `IsError`), so it drops the session and arms the 5s→60s backoff.
- `deny` is checked in `call_tool` before `registry.call_tool`, so a denied tool never opens a
  connection.
- `/api/v1/status` (and `list_servers`) must stay network-free; it reads `Registry::snapshot()` only.
- `POST /upload/<server>` stores files in the gateway cache (`upload_ttl`, `max_upload`, MCP token,
  `upload_requires_any`) without contacting the upstream. `call_tool` resolves upload references
  through the explicit per-upstream `upload` policy (`http_upload`, `inline_base64`, `inline_text`,
  `local_path`); it must never expose upstream credentials to the client.
- Expired/unknown upload ids fail `call_tool` with a clear error. `http_upload` requires an explicit
  absolute `upload.url`; there is no legacy `upload_url` derivation/fallback.

## Configuration

- `docs/02_management_api.md` is the v1 contract for the separate management listener
  (`/api/v1/*`, SSE) and config hot reload. It is shared with the Rust GUI
  (`gateway-api` / `gateway-gui`) and the Rust gateway.
- Only `servers` hot-reloads; changes to `listen`, `path`, `token`, `management`, timeouts,
  `schema_ttl`, `max_tool_pages`, `max_upload`, `upload_ttl` set `restart_required`. API writes are atomic and
  preserve `${ENV}` placeholders; the watcher polls every 500 ms by content hash.
- Upload staging lives in the platform cache dir, not in config. `upload.mode` is required when
  `upload` is present and is one of `http_upload`, `inline_base64`, `inline_text`, `local_path`;
  `http_upload` requires absolute `upload.url`.
- `config.json` is never committed; `config.example.json` is. Secrets come from `${ENV}`; an unset
  variable fails startup.
- Unknown JSON fields are rejected on purpose — a typo should fail at startup, not silently disable a
  timeout.

## Rust workspace

- The workspace root is the repository root (`Cargo.toml` / `Cargo.lock`); crates live under
  `crates/`: `gateway-common` (shared DTOs, paths, fs helper), `gateway-api` (client),
  `gateway-gui` (egui desktop app), `gateway-core` (config, registry, session adapters, tools,
  upload, management plane), and `mcp-gateway` (the production gateway binary). Keep the workspace
  compiling on main; run `cargo fmt --all -- --check` and `cargo test --workspace`.
- The gateway is deployed on this Linux host from `crates/mcp-gateway`; macOS/Windows polish and GUI
  enhancements are tracked in `docs/03_platform_tls.md` and `PROGRESS.md`.

## Tests

- Unit tests use fake sessions and an injected dialer; no external network.
- `crates/mcp-gateway/tests/functional.rs` starts fake upstreams and the real `mcp-gateway` binary on
  loopback ports, covering MCP over stdio + HTTP, management API/hot reload/SSE, and upload modes.
- `crates/gateway-core/tests/https_rustls.rs` verifies HTTPS upstreams with rustls + ring using a
  self-signed test CA trusted via `SSL_CERT_FILE` (Linux); no OpenSSL/dev dependency.
- Status/summary formatting and the catalog budget are the regression surface for token cost.
