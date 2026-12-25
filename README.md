# mcp-gateway

One MCP server in front of several upstream MCP servers. It keeps its own tool catalog tiny (3 tools),
connects to an upstream only when that upstream is used, and exposes upstream health to the agent and a
separate management API/event stream for a GUI.

The gateway is implemented in Rust; the workspace lives at the repository root with crates under
[`crates/`](crates/). Design:
[`docs/00_basic_design.md`](docs/00_basic_design.md) · Management API:
[`docs/02_management_api.md`](docs/02_management_api.md) · TLS/cross-platform notes:
[`docs/03_platform_tls.md`](docs/03_platform_tls.md) · Deployment:
[`docs/04_platform_deployment.md`](docs/04_platform_deployment.md)

## Why

Every connected MCP server costs its whole `tools/list` payload on every model request. Measured on
`redmine-mcp`: 9 tools = 9,238 bytes ≈ 2.4k tokens, before instructions. The gateway replaces that with
three tools (< 1.5 KB, enforced by a test), and an upstream's schema is only fetched when that upstream
is actually used.

## Build and test

The Cargo workspace lives at the repository root, with crates under `crates/`:

```
crates/gateway-common/ # shared DTOs, platform paths, atomic file replace helper
crates/gateway-api/    # management API client (GUI)
crates/gateway-gui/    # egui/eframe desktop GUI
crates/gateway-core/   # config, registry, session adapters, MCP tools, upload, management plane
crates/mcp-gateway/    # gateway binary (MCP over stdio and Streamable HTTP + management listener)
```

The gateway uses **rustls + ring** (no OpenSSL runtime dependency). Linux production binaries are
statically linked with musl; building the static Linux binary needs the musl Rust target and a musl C
compiler for ring:

```bash
rustup target add x86_64-unknown-linux-musl
sudo apt-get install -y musl-tools    # provides musl-gcc / x86_64-linux-musl-gcc
```

```bash
cargo check --workspace
cargo test --workspace
cargo build --release --target x86_64-unknown-linux-musl -p mcp-gateway
# static binary: target/x86_64-unknown-linux-musl/release/mcp-gateway
cargo run -p gateway-gui          # desktop GUI (optional)
```

Tests use fake upstreams and an injected dialer; no external network is needed.
`crates/mcp-gateway/tests/functional.rs` starts the real gateway binary and exercises MCP over
HTTP/stdio, management API/hot reload/SSE, and all upload modes.
`crates/gateway-core/tests/https_rustls.rs` checks an HTTPS upstream with rustls + ring using a
self-signed test CA trusted only in the test process via `SSL_CERT_FILE`.

## Management GUI

`gateway-gui` is a cross-platform egui/eframe application (X11 + Wayland on Linux, native on
macOS/Windows). It connects to the management listener and provides:

- **Status**: live upstream state table, `config_rev`, `reload_error`, `restart_required`, Refresh
  and Reload config.
- **Upstreams**: list/select upstreams, edit config JSON, add/save/delete (with `If-Match` revision
  checks), and Probe.
- **Config**: view/edit the raw config JSON, save via `PUT /api/v1/config`, reload from disk.
- **Events**: background SSE subscription triggers automatic status/upstream refreshes.
- **Connection settings**: stored at the platform config path
  (`~/.config/mcp-gateway/gui.json` on Linux, `~/Library/Application Support/mcp-gateway/gui.json`
  on macOS, `%APPDATA%\mcp-gateway\gui.json` on Windows; mode 0600 on Unix).
  `MCP_GATEWAY_MANAGEMENT_URL` and `MCP_GATEWAY_ADMIN_TOKEN` override the settings file at startup.

```bash
cargo run -p gateway-gui
```

## Configure

Copy [`config.example.json`](config.example.json) to the platform config path
(`~/.config/mcp-gateway/config.json` on Linux when `XDG_CONFIG_HOME` is unset,
`~/Library/Application Support/mcp-gateway/config.json` on macOS,
`%APPDATA%\mcp-gateway\config.json` on Windows) with mode 600. `mcp-gateway --config PATH`
overrides it. `${VAR}` is expanded from the environment; an unset variable is a startup error.

| Field | Meaning |
|---|---|
| `listen` | array of `host:port` addresses (default `127.0.0.1:8930`); a non-loopback address requires `token` |
| `path` | MCP endpoint, default `/mcp` |
| `token` | bearer token for the MCP endpoint and `/upload/<server>` (empty only on loopback) |
| `idle_timeout` | close an upstream after this long unused (default `60s`) |
| `connect_timeout` | per-connect deadline (default `10s`) |
| `call_timeout` | per-tool-call deadline (default `120s`) |
| `schema_ttl` | tool-catalog cache lifetime (default `5m`) |
| `max_tool_pages` | max pages followed while listing one upstream's tools (default `100`; `0` falls back to default) |
| `max_upload` | cap for `POST /upload/<server>` in bytes (default 25 MiB) |
| `upload_ttl` | gateway staging lifetime for uploaded files (default `15m`) |
| `servers.<name>` | `http` (`url`, `headers`) or `stdio` (`command`, `env`, `cwd`); optional per-upstream `idle_timeout`; optional explicit `upload` policy (`mode`, `url`); optional `upload_requires_any` |
| `allow` / `deny` | tool name lists (`*` supported); `deny` wins and is checked before connecting |
| `upload_requires_any` | tools whose permission enables `/upload/<server>`; default `["create_issue","update_issue"]`, use `["write"]` for obsitrace, `[]` disables |
| `management.listen` / `management.token` | separate management listener for `/api/v1/*` + SSE; disabled when `listen` is empty; `token` is required when enabled |

There is no `status_token` or legacy `upload_url` field. Unknown JSON fields are rejected.

## Management API and hot reload

The management plane runs on its own listener with its own bearer token (`management.token`,
distinct from the MCP token). Editing `config.json` (by an agent or a human) is picked up within
~500 ms: valid changes reconcile upstreams and bump `config_rev`; invalid changes keep the old
config and expose `reload_error`. Changes outside `servers` set `restart_required`. The full
HTTP/SSE contract lives in [`docs/02_management_api.md`](docs/02_management_api.md).

## Run

```bash
mcp-gateway --config ~/.config/mcp-gateway/config.json             # HTTP
mcp-gateway --config ~/.config/mcp-gateway/config.json --stdio     # stdio
```

`GET /api/v1/status` on the management listener (bearer `management.token`) returns:

```json
{"generated_at":"2026-12-24T08:15:44Z","config_rev":1,"reload_error":null,
 "restart_required":false,"servers":[
  {"name":"redmine","transport":"http","state":"up","tools":9,"latency_ms":31,
   "last_ok":"2026-12-24T08:15:40Z","last_error":null,"retry_in_s":0}]}
```

`state` is `up` (live session), `idle` (used before, now closed), `down` (last attempt failed) or
`unknown` (never used). Reading status never opens a connection.

## Tools

| Tool | Purpose |
|---|---|
| `list_servers` | state, tool count, latency, last error per upstream |
| `list_tools` | compact index (`server`, `q`, `full`); `full=true` returns the JSON Schema |
| `call_tool` | `server`, `tool`, `arguments` — arguments pass through unchanged (except upload resolution below) |

A result above 256 KiB is truncated with a visible marker. Upstream `IsError` results keep their text
and gain a `[server/tool]` prefix.

## Gateway-local upload staging

Clients stage a file in the gateway cache; no upstream is contacted and no upstream process/connection
is needed at upload time:

```
POST http://127.0.0.1:8930/upload/<server>?filename=report.pdf
Authorization: Bearer <token>            # the MCP token, not the management token
Content-Type: application/octet-stream

→ 201 {"id":"gwup_...","filename":"report.pdf","size":123,"expires_at":"..."}
```

Files live under the platform cache directory: on Linux `$XDG_CACHE_HOME/mcp-gateway/uploads` (or
`~/.cache/mcp-gateway/uploads`), on macOS `~/Library/Caches/mcp-gateway/uploads`, on Windows
`%LOCALAPPDATA%\mcp-gateway\uploads`. Directories are private (0700) and files are mode 0600 on Unix.
Files expire after `upload_ttl` (default `15m`) and are cleaned up in the background. Uploads still
require at least one of the upstream's `upload_requires_any` tools to be allowed. Because staging is
gateway-owned, idle-closing or restarting an upstream does not invalidate staged files.

When `call_tool` forwards arguments, it recursively resolves staged upload references:
`{"$gateway_upload":"gwup_..."}` and bare `gwup_...` strings are replaced according to the
upstream's explicit `upload` policy:

| `upload.mode` | What the upstream tool receives |
|---|---|
| `http_upload` | The gateway POSTs the cached file to the required `upload.url` with upstream headers, existing query parameters plus `filename`, and an `application/octet-stream` body; substitutes the returned JSON `id` |
| `inline_base64` | Base64 string of the file contents |
| `inline_text` | UTF-8 file contents (invalid UTF-8 is rejected) |
| `local_path` | Absolute path of the cached file (for local/shared-filesystem upstreams) |

Upload references are resolved lazily at call time; expired/unknown ids fail the call with a clear
error.

The neutral `mcp-upload` helper lives in `skills/mcp-upload/`:
`python3 skills/mcp-upload/scripts/mcp_upload.py --server <upstream> --path FILE`. It reads its own
client config, `client.json` under the platform config dir (Linux `~/.config/mcp-gateway`, macOS
`~/Library/Application Support/mcp-gateway`, Windows `%APPDATA%\mcp-gateway`; `url` + gateway `token`
only), so a client machine never needs the gateway's `config.json`. Upstream-specific skills (Redmine
attachments, Obsidian document bodies) reference it. Python tests: `python3 -m unittest discover -s
skills/mcp-upload/tests -v`.

## Security

- Upstream credentials live in the config file or its environment; nothing is written back.
- Two tokens: `token` for MCP (including `/upload/<server>`) and a separate `management.token` for
  the management API listener. Both are compared in constant time.
- Status endpoints never include expanded credentials; tool arguments are not logged at info level.
- A gateway makes client-side per-tool permissions impossible (there is only `gateway_call_tool`), so
  put the policy in `allow`/`deny` and keep upstream servers' own read-only modes on.

## License

MIT — see [LICENSE](LICENSE).
