# mcp-gateway

One MCP server in front of several upstream MCP servers. It keeps its own tool catalog tiny (3 tools),
connects to an upstream only when that upstream is used, and exposes upstream health to the agent and a
separate management API/event stream for a GUI.

Design: [`docs/00_basic_design.md`](docs/00_basic_design.md) · Management API: [`docs/02_management_api.md`](docs/02_management_api.md)

## Why

Every connected MCP server costs its whole `tools/list` payload on every model request. Measured on
`redmine-mcp`: 9 tools = 9,238 bytes ≈ 2.4k tokens, before instructions. The gateway replaces that with
three tools (< 1.5 KB, enforced by a test), and an upstream's schema is only fetched when that upstream
is actually used.

## Build and test

```bash
go build ./...
go test ./...                # unit tests, no network
go vet ./...
gofmt -w .

go test ./internal/gateway -run TestCatalogBudget -v   # the token-budget guard
```

## Rust workspace

`rust/` holds the shared `gateway-api` client, the egui desktop GUI (`gateway-gui`), and the Rust
gateway crates under development (`gateway-core`, `mcp-gateway`). The Rust gateway is not deployed
yet; the Go gateway remains the production binary. See [`rust/README.md`](rust/README.md).

Live test against a running `redmine-mcp` (not part of CI):

```bash
./scripts/functional.sh /path/to/redmine-mcp.env
```

It builds the binary, starts it on a free port, points it at the upstream from that env file, and
verifies list/call/deny/status through the real HTTP transport.

## Configure

Copy [`config.example.json`](config.example.json) to `~/.config/mcp-gateway/config.json` (mode 600).
`${VAR}` is expanded from the environment; an unset variable is a startup error.

| Field | Meaning |
|---|---|
| `listen` | comma-separated `host:port` list; a non-loopback address requires `token` |
| `path` | MCP endpoint, default `/mcp` |
| `token` | bearer token for the MCP endpoint (empty only on loopback) |
| `status_token` | bearer token for `GET /status`; empty disables that endpoint |
| `idle_timeout` | close an upstream after this long unused (default `60s`) |
| `connect_timeout` | per-connect deadline (default `10s`) |
| `call_timeout` | per-tool-call deadline (default `120s`) |
| `schema_ttl` | tool-catalog cache lifetime (default `5m`) |
| `max_upload` | cap for `POST /upload/<server>` (default 25 MiB) |
| `upload_ttl` | gateway staging lifetime for uploaded files (default `15m`) |
| `servers.<name>` | `http` (`url`, `headers`, optional `upload_url`) or `stdio` (`command`, `env`, `cwd`); optional per-upstream `idle_timeout` overrides the global value; optional `upload` policy (`mode`, `url`) |
| `allow` / `deny` | tool name lists (`*` supported); `deny` wins and is checked before connecting |
| `upload_requires_any` | tools whose permission enables `/upload/<server>`; default `["create_issue","update_issue"]`, use `["write"]` for obsitrace, `[]` disables |
| `management.listen` / `management.token` | separate management listener for `/api/v1/*` + SSE; disabled when `listen` is empty; `token` is required when enabled |

## Management API and hot reload

The management plane runs on its own listener with its own bearer token (`management.token`,
distinct from the MCP token). Editing `config.json` (by an agent or a human) is picked up within
~500 ms: valid changes reconcile upstreams and bump `config_rev`; invalid changes keep the old
config and expose `reload_error`. The full HTTP/SSE contract lives in
[`docs/02_management_api.md`](docs/02_management_api.md).

## Run

```bash
mcp-gateway --config ~/.config/mcp-gateway/config.json             # HTTP
mcp-gateway --config ~/.config/mcp-gateway/config.json --stdio     # stdio
```

`GET /status` (bearer `status_token`) returns:

```json
{"generated_at":"2026-11-17T12:15:44Z","servers":[
  {"name":"redmine","transport":"http","state":"up","tools":9,"latency_ms":31,
   "last_ok":"2026-11-17T12:15:40Z","last_error":null,"retry_in_s":0}]}
```

`state` is `up` (live session), `idle` (used before, now closed), `down` (last attempt failed) or
`unknown` (never used). Reading status never opens a connection.

## Tools

| Tool | Purpose |
|---|---|
| `list_servers` | state, tool count, latency, last error per upstream |
| `list_tools` | compact index (`server`, `q`, `full`); `full=true` returns the JSON Schema |
| `call_tool` | `server`, `tool`, `arguments` — arguments pass through unchanged |

A result above 256 KiB is truncated with a visible marker. Upstream `IsError` results keep their text
and gain a `[server/tool]` prefix.

## Gateway-local upload staging

Clients stage a file in the gateway cache; no upstream is contacted and no upstream process/connection
is needed at upload time:

```
POST http://127.0.0.1:8930/upload/<server>?filename=report.pdf
Authorization: Bearer <token>            # the MCP token, not the status token
Content-Type: application/octet-stream

→ 201 {"id":"gwup_...","filename":"report.pdf","size":123,"expires_at":"..."}
```

Files live under the platform cache directory (`$XDG_CACHE_HOME/mcp-gateway/uploads` on Linux) and
expire after `upload_ttl` (default `15m`). Uploads still require at least one of the upstream's
`upload_requires_any` tools to be allowed. Because staging is gateway-owned, idle-closing or
restarting an upstream does not invalidate staged files.

When `call_tool` forwards arguments, it recursively resolves staged upload references:
`{"$gateway_upload":"gwup_..."}` (and bare `gwup_...` strings, for backwards compatibility) are
replaced according to the upstream's `upload` policy:

| `upload.mode` | What the upstream tool receives |
|---|---|
| `http_upload` | The gateway POSTs the cached file to `upload.url` (or legacy `upload_url`, defaulting to the upstream URL with `/mcp` replaced by `/upload`) with upstream headers, and substitutes the returned `id` |
| `inline_base64` | Base64 string of the file contents |
| `inline_text` | UTF-8 file contents (invalid UTF-8 is rejected) |
| `local_path` | Absolute path of the cached file (for local/shared-filesystem upstreams) |

Upload references are resolved lazily at call time; expired/unknown ids fail the call with a clear
error.

The neutral `mcp-upload` helper lives in `skills/mcp-upload/`:
`python3 skills/mcp-upload/scripts/mcp_upload.py --server <upstream> --path FILE`. It reads its own
client config, `~/.config/mcp-gateway/client.json` (`url` + gateway `token` only), so a client machine
never needs the gateway's `config.json`. Upstream-specific skills (Redmine attachments, Obsidian
document bodies) reference it.

## Security

- Upstream credentials live in the config file or its environment; nothing is written back.
- Three tokens: `token` for MCP, `status_token` for legacy `/status`, and a separate
  `management.token` for the management API listener.
- Status endpoints never include expanded credentials; tool arguments are not logged at info level.
- A gateway makes client-side per-tool permissions impossible (there is only `gateway_call_tool`), so
  put the policy in `allow`/`deny` and keep upstream servers' own read-only modes on.

## License

MIT — see [LICENSE](LICENSE).
