# mcp-gateway — Basic Design

| | |
|---|---|
| Status | Implemented; production on Linux |
| Purpose | One MCP server in front of N upstream MCP servers |
| Language | Rust **edition 2021**, `rmcp` **3.16**, `rustls` + ring (musl static on Linux) |
| Transports | stdio and Streamable HTTP |
| Management/UI | `docs/02_management_api.md` + Rust GUI (`crates/gateway-gui`, egui) |
| Relation | Sibling project to `redmine-mcp`; shares its config/transport patterns |

---

## 1. Problem and goals

OpenCode pays for every connected MCP server twice: a connection at startup, and the whole
`tools/list` catalog on every model request. Measurements from `redmine-mcp`:

| Measurement | Value |
|---|---|
| 9 tools, `tools/list` JSON | **9,238 bytes** ≈ 2.4k tokens |
| Server instructions | ~800 bytes ≈ 0.2k tokens |
| One `search_issues` page (25 issues) | 2,527 chars ≈ 0.99k tokens (raw JSON: 28,622 chars) |

With six servers connected, 10k–20k tokens of catalog are injected per request. `mcp-gateway`
collapses that to one small catalog and pays an upstream's schema only when that upstream is
actually used.

### Goals

1. One MCP server whose own catalog is tiny (target < 1.5 KB for all of its tools).
2. Lazy upstream connections: connect on first use, disconnect after an idle timeout.
3. Full fidelity for tool calls: arguments and results pass through untouched.
4. Per-upstream status visible to the agent (a tool) and to humans (management API / `gateway-gui`).
5. Per-upstream allow/deny enforced by the gateway, replacing the client-side permissions that a
   gateway makes impossible.

### Non-goals (v1)

- Proxying MCP **resources**, **prompts**, **sampling**, **elicitation** or progress notifications.
  Only `tools/list` and `tools/call` are forwarded.
- Cross-server transactions, retries of write calls, or query fan-out.
- Being a security boundary between upstreams: one process holds all upstream credentials.
- Hot reload of listener/auth/timeout settings; only `servers` hot-reloads (changes elsewhere set
  `restart_required`, see `docs/02_management_api.md`).
- Replacing the upstream servers. They keep running exactly as today.

---

## 2. Architecture

```
Cargo.toml                        workspace root
crates/gateway-core/src/config.rs   JSON config, ${ENV} expansion, validation
crates/gateway-core/src/registry.rs upstream table, connections, single-flight, idle close, hot Update
crates/gateway-core/src/session.rs  stdio/HTTP MCP upstream adapters (rustls + ring)
crates/gateway-core/src/gateway.rs  the three MCP tools; schema cache; result passthrough
crates/gateway-core/src/upload.rs   gateway-local upload staging + lazy resolution
crates/gateway-core/src/mgmt.rs     hot-reloaded config, management API v1, SSE events
crates/mcp-gateway/src/main.rs      CLI, MCP server over HTTP/stdio, listeners + wiring
crates/gateway-common/              shared DTOs, platform paths, atomic file replace helper
crates/gateway-api/                 management API client (GUI)
crates/gateway-gui/                 egui/eframe desktop GUI
docs/00_basic_design.md             this file
```

Boundaries:

- `gateway-core::registry` knows nothing about MCP tool schemas; it owns connections and calls.
- `gateway-core::gateway` translates MCP requests into registry calls; it is the only module that
  turns gateway tool requests into upstream calls.
- `/api/v1/status` is read-only over the registry snapshot and never opens a connection.
- `gateway-core::mgmt` owns the raw config, watches/caches it, and serves `/api/v1/*` on the
  management listener; see `docs/02_management_api.md`.

The gateway is a **normal MCP server** from OpenCode's perspective. It is configured once, next to
the existing servers, and the upstreams disappear from `opencode` config entirely.

---

## 3. Tool surface (normative)

Three tools. Every byte here is paid on every request, so the descriptions stay short and the
schemas stay flat.

| Tool | Input | Output |
|---|---|---|
| `list_servers` | — | one line per upstream: `name state tools latency last_error` |
| `list_tools` | `server`, optional `q`, `full` | compact index by default; full JSON Schema for one server when `full: true` |
| `call_tool` | `server`, `tool`, `arguments` (object) | the upstream result, unchanged |

### `list_servers`

Doubles as the agent-facing health tool:

```
# server | transport | state | tools | latency_ms | last_error
redmine | http | up | 9 | 12 | -
reviewboard | http | down | - | - | connect: dial tcp ... refused (retry in 3s)
```

States: `up`, `idle` (connected before, currently closed), `down`, `unknown` (never used).
`list_servers` never touches the network; it reads the registry snapshot, so a never-used
upstream stays `unknown` until something calls it.

### `list_tools`

- Default (`full: false`): ≤ 1 line per tool — `name — first sentence (args: project?, limit?)`.
  Enough for the model to pick a tool without loading every schema.
- `full: true`: the upstream's `inputSchema` verbatim, for the tools matching `q` or all of them.
  This is the only place an upstream's 2.4 KB schema is paid, and only when that server is used.
- The index is cached per upstream for `schema_ttl` (default 5m); the cache expires after the TTL
  (list_changed notifications are not subscribed to).
- Pagination follows `nextCursor` until exhausted, with `max_tool_pages` (default 100) as a safety
  cap; a repeated cursor is treated as an upstream protocol error.

### `call_tool`

```json
{ "server": "redmine", "tool": "search_issues", "arguments": { "project": "web", "limit": 5 } }
```

- `arguments` is accepted as a JSON object (`map[string]any`) and forwarded unchanged; the gateway
  does not mirror or re-type upstream schemas. (Known limitation: integers above 2^53 may lose
  precision through `float64`.)
- The upstream's `CallToolResult.Content` is returned as the gateway's own content. Text stays
  text; images and embedded resources are forwarded as-is.
- `IsError` from the upstream is propagated, with a `[server/tool]` prefix so the model can tell
  which side failed.
- A result larger than 256 KiB is truncated with an explicit `… (truncated, N bytes total)` marker.
  Nothing else is trimmed: upstream servers already format their output.

### Why not name tools `<server>_<tool>` and expose them all?

That is the "proxy-all" variant. It keeps per-tool client permissions but pays every upstream
catalog on every request, i.e. it saves nothing. It is only worth adding later as an opt-in
`mirror: true` per server for a hot upstream used in every turn.

### Explicitly lost

Client-side permissions like `{"action":"redmine_sh_update_issue","effect":"deny"}` no longer
exist; there is only `gateway_call_tool`. The gateway therefore owns enforcement:

```json
{ "allow": ["search_issues", "get_issue"], "deny": ["update_issue", "create_issue", "log_time"] }
```

`deny` wins over `allow`; an empty `allow` means "everything not denied". Denial is checked before
connecting, so a blocked call never opens a connection.

### Gateway-local staging (upload)

`POST /upload/<server>?filename=<name>` (MCP token, `max_upload` cap) stores the body in the
gateway's own platform cache directory (`$XDG_CACHE_HOME/mcp-gateway/uploads` or `~/.cache/mcp-gateway/uploads`
on Linux, `~/Library/Caches/mcp-gateway/uploads` on macOS, `%LOCALAPPDATA%\mcp-gateway\uploads` on
Windows) without contacting the upstream, and returns
`{"id":"gwup_...","filename":...,"size":...,"expires_at":...}`. Files expire after `upload_ttl`
(default 15m) and are cleaned up in the background. The upstream may be stopped or disconnected;
staging is independent of upstream lifecycle.

When `call_tool` forwards arguments, the gateway resolves staged upload references recursively:
`{"$gateway_upload": "gwup_..."}` and bare `gwup_...` strings are replaced according to the
upstream's explicit `upload` policy:

| `upload.mode` | Resolution |
|---|---|
| `http_upload` | Gateway POSTs the cached file to the required `upload.url` with upstream headers, preserves existing query params and adds `filename`, sends `application/octet-stream`, and substitutes the returned JSON `id` |
| `inline_base64` | Base64 of the file bytes |
| `inline_text` | File bytes as UTF-8 text (rejects invalid UTF-8) |
| `local_path` | Absolute path of the cached file (for local/shared-filesystem stdio upstreams) |

A missing/expired upload or unconfigured mode fails the call with a clear error. Uploads still
require at least one `upload_requires_any` tool to be allowed. There is no legacy `upload_url`
field or automatic `/upload` URL derivation; `upload.mode` must be explicit and `http_upload`
requires `upload.url`.

---

## 4. Upstream configuration

One JSON file, `~/.config/mcp-gateway/config.json`, mode 600. `${VAR}` is expanded from the
environment so keys can stay out of the file.

```json
{
  "listen": ["127.0.0.1:8930"],
  "path": "/mcp",
  "token": "${MCP_GATEWAY_TOKEN}",
  "idle_timeout": "60s",
  "connect_timeout": "10s",
  "call_timeout": "120s",
  "schema_ttl": "5m",
  "max_tool_pages": 100,
  "servers": {
    "redmine": {
      "transport": "http",
      "url": "http://127.0.0.1:8080/mcp",
      "headers": { "Authorization": "Bearer ${REDMINE_MCP_TOKEN}" }
    },
    "redmine-sh": {
      "transport": "http",
      "url": "http://127.0.0.1:8081/mcp",
      "headers": { "Authorization": "Bearer ${REDMINE_SH_MCP_TOKEN}" },
      "allow": ["search_issues", "get_issue", "list_projects", "list_metadata"]
    },
    "reviewboard": {
      "transport": "stdio",
      "command": ["/usr/local/bin/reviewboard-mcp"],
      "env": { "REVIEWBOARD_TOKEN": "${RB_TOKEN}" },
      "cwd": "/path/to/reviewboard-mcp"
    }
  }
}
```

Rules:

- `listen` accepts the same comma-separated form as `redmine-mcp`; every address is bound before
  serving, and a non-loopback address requires `token`.
- A `stdio` upstream is spawned on demand and killed after `idle_timeout`; its stderr is copied to
  the gateway log with a `[server]` prefix.
- Unknown fields are rejected (`serde(deny_unknown_fields)`) so typos fail at startup, not at 3 a.m.
- A config error aborts startup. An unreachable upstream does not: it becomes `down` in status.
- `management.listen` + `management.token` run the separate admin plane (`/api/v1/*`); the two
  bearer tokens are distinct.

---

## 5. Connection lifecycle

Per upstream, keyed by name:

1. `call_tool` / `list_tools(full)` asks the registry for a live session.
2. If none and no failure backoff is active: connect (`connect_timeout`), send `initialize`, then
   `notifications/initialized`. Connect attempts are **single-flight** — concurrent callers wait on
   the same attempt instead of spawning two `stdio` processes.
3. On success: store the session, record `last_ok`, schedule idle close.
4. On failure: record the error and a backoff deadline (5s, doubled to a 60s cap). Callers get an
   actionable error immediately; they do not wait for a retry.
5. Idle timer: close the session after `idle_timeout` with no calls. `list_tools` cache survives.

Guarantees:

- At most one session per upstream.
- No task or child process outlives its session: close cancels the transport and waits.
- Shutdown (SIGTERM/SIGINT) closes every session before exit.
- A dead upstream never blocks calls to healthy ones; each call has its own `call_timeout`.

---

## 6. Status endpoint

Status is served by the management plane on its own listener (`management.listen`) with the
`management.token`, superseding the removed Go-era `GET /status` endpoint. Full contract:
`docs/02_management_api.md`.

```
GET /api/v1/status
Authorization: Bearer <management.token>
```

```json
{
  "generated_at": "2026-12-24T11:20:03Z",
  "config_rev": 3,
  "reload_error": null,
  "restart_required": false,
  "servers": [
    { "name": "redmine", "transport": "http", "state": "up", "tools": 9,
      "latency_ms": 12, "last_ok": "2026-12-24T11:19:58Z", "last_error": null,
      "retry_in_s": 0 },
    { "name": "reviewboard", "transport": "http", "state": "down", "tools": 0,
      "latency_ms": null, "last_ok": null,
      "last_error": "connect: ... connection refused", "retry_in_s": 3 }
  ]
}
```

- `state` is computed from the registry snapshot, not polled: `up`, `idle`, `down` or `unknown`.
- Reading status never opens a connection; `POST /api/v1/upstreams/{name}/probe` explicitly
  connects for manual diagnostics.
- Errors are strings, already redacted (§8): no headers, no tokens, no request bodies.

---

## 7. Management plane and GUI

The TUI plugin and web badge were removed. The management listener serves `/api/v1/*` on a separate
port with a separate `management.token`: status, config/upstreams CRUD, probe, manual reload and SSE
events. The intended GUI is a Rust/egui application using the shared `crates/gateway-api` crate. The
full HTTP/SSE contract is `docs/02_management_api.md`.

---

## 8. Security

- Upstream credentials live only in the config file (600) or its environment; `${VAR}` is resolved
  at startup and never written back.
- Two tokens: `token` for MCP (including `/upload/<server>`), and `management.token` for
  the management listener. Both compared in constant time.
- Status endpoints never include expanded credentials; the raw config API keeps `${ENV}`
  placeholders. Tool arguments are not logged at info level.
- `list_tools(full)` returns upstream schemas, which are public API surface; `call_tool` never logs
  `arguments` at info level (debug only, and then redacted by key name matching
  `token|key|secret|password|authorization`).
- Deny rules are checked before connecting, so a disallowed tool cannot even be probed.
- The gateway trusts upstream `IsError`/annotations; it does not try to decide what is destructive.
  Write protection is the deny list plus each upstream's own read-only mode.

---

## 9. Token budget

Target, measured the same way as the baseline:

| Item | Budget |
|---|---|
| Gateway `tools/list` JSON (3 tools) | < 1,536 bytes |
| Gateway instructions | < 512 bytes |
| Total per request | ~0.5k tokens |

Baseline to beat: two `redmine-mcp` servers alone are 2 × 9,238 B ≈ 4.8k tokens per request, before
instructions. A regression test asserts the 1,536-byte ceiling so tool descriptions cannot grow
silently.

The gateway's own result sizes are the upstream's; no extra formatting is added beyond the
`[server/tool]` prefix on errors.

---

## 10. Failure modes

| Failure | Behaviour |
|---|---|
| Upstream down at call time | Error with the underlying cause + retry hint; `list_servers` shows `down`; other upstreams unaffected |
| Upstream hangs | `call_timeout` cancels the call; the session is closed and re-created on next use |
| stdio child dies | Session close is detected; next call reconnects (subject to backoff) |
| Bad config entry | Startup fails with the field path, before any listener binds |
| Management API unreachable | GUI degrades; MCP traffic unaffected |
| Huge upstream result | Truncated at 256 KiB with a visible marker |
| Unknown tool name | `call_tool` returns the upstream's error unchanged, prefixed |

---

## 11. Testing

- **Registry**: single-flight (two concurrent connects produce one session), idle close, backoff
  after failure, shutdown closes everything. Fake upstreams via an injected dialer and in-memory
  sessions, plus real stdio/HTTP adapters in functional tests.
- **Tools**: passthrough fidelity — arguments arrive byte-identical, text/image content survives,
  `IsError` propagates, truncation marker appears above the cap.
- **Config**: `${VAR}` expansion, unknown-field rejection, comma-separated `listen`, non-loopback
  requires a token, deny-before-connect, explicit upload policy validation.
- **Management plane**: auth separation, hot reload/diff semantics, validation failures, file
  watcher, CRUD/reload/probe, If-Match conflicts, SSE events (`gateway-core::mgmt`).
- **Upload**: cache save/size/expiry/cleanup, each mode (`http_upload`, `inline_base64`,
  `inline_text`, `local_path`), lazy resolution, auth/policy gate, upstream headers/query/body.
- **Functional**: `mcp-gateway/tests/functional.rs` starts the real binary plus fake upstreams and
  exercises MCP stdio/HTTP, management API/hot reload/SSE, and all upload modes.
- **Catalog budget**: assert `tools/list` JSON < 1,536 bytes (the regression that protects the
  whole point of the project).
- **TLS**: HTTPS upstream through rustls + ring (`crates/gateway-core/tests/https_rustls.rs`).

---

## 12. Milestones

1. **M1** — config, registry, three tools, stdio + HTTP transports. Gateway usable against
   `redmine` and `redmine-sh`; measure the catalog and the first real savings.
2. **M2** — management listener/API, config hot reload + SSE, future Rust GUI.
3. **M3 (optional)** — `mirror: true` per server for hot upstreams; progress forwarding; resource
   passthrough. Only if M1/M2 measurements ask for it.

---

## 13. When not to build this

Do not deploy the gateway if any of these hold:

- Fewer than ~4 MCP servers, all used daily. Manual `/mcps` toggling or per-project configs save
  the same tokens with zero moving parts.
- Per-tool client permissions are load-bearing. The gateway downgrades them to a single
  `gateway_call_tool` action; its allow/deny list is a real substitute but lives in another process
  and another file.
- Clients need MCP resources, prompts or progress. v1 does not forward them.

---

## 14. Open questions

1. Whether `list_tools(full)` should include upstream annotations (`readOnlyHint`), which would let
   the model avoid write tools without guessing from names.
2. Whether idle-closing `stdio` upstreams is worth it for a binary that starts in 50 ms — measure
   spawn cost before adding complexity (per-upstream `idle_timeout` covers browser-like upstreams).
