# Management Plane & Config Hot Reload (API v1)

Companion to `00_basic_design.md`. This is the contract shared by the Rust gateway
(`crates/gateway-core` / `crates/mcp-gateway`) and the Rust GUI (`crates/gateway-api` /
`crates/gateway-gui`).

## 1. Two planes

| Plane | Listener | Endpoints | Auth |
|---|---|---|---|
| Business MCP | `listen` (default `127.0.0.1:8930`) | `<path>` (`/mcp`), `/upload/<server>` | `token` (MCP bearer) |
| Management | `management.listen` (disabled when empty) | `/api/v1/*` | `management.token` (admin bearer, required whenever `management.listen` is set) |

The management plane is a separate listener, not a path prefix on the business listener. A business
`token` cannot call `/api/v1/*`; an admin token cannot call `/mcp`.

Config example:

```json
{
  "listen": ["127.0.0.1:8930"],
  "token": "${MCP_GATEWAY_TOKEN}",
  "management": {
    "listen": ["127.0.0.1:8931"],
    "token": "${MCP_GATEWAY_ADMIN_TOKEN}"
  },
  "servers": { "redmine": { "transport": "http", "url": "http://127.0.0.1:8888/mcp" } }
}
```

## 2. Config reload semantics

Source of truth: `config.json`. It keeps `${ENV}` placeholders; secrets are expanded only in memory.

- The gateway polls the file every 500 ms (content hash; robust against temp-file+rename edits).
- On valid change: parse + validate, reconcile upstreams, increment `config_rev`, clear
  `reload_error`, emit `config.reloaded`.
- On invalid change: keep the previous config active, record `reload_error`, leave `config_rev`
  unchanged, emit `config.reload_failed`. Re-saving the same invalid bytes does not emit again.
- `config_rev` starts at `1` for the startup config and increments on every accepted change
  (watcher, API write, or manual reload).
- Only `servers` is hot-reloadable. Changes to `listen`, `path`, `token`, `management`, timeouts
  (`idle_timeout`, `connect_timeout`, `call_timeout`), `schema_ttl`, `max_tool_pages`, `max_upload`, or `upload_ttl`
  set `restart_required: true`; the running process keeps its startup values until restarted.
- Upstream diff: unchanged entries keep sessions and tool caches; added entries start `unknown`;
  changed entries are retired (old session closes when in-flight calls finish); removed entries
  disappear from `list_servers` and `/api/v1/*`.
- API writes validate before touching disk, write atomically (temp file + fsync + rename, keeping
  file mode), then apply immediately. The watcher sees the same hash and skips a second reload.
- The raw config returned by the API never contains expanded environment secrets.

## 3. Endpoints

All responses are JSON (`Content-Type: application/json`) unless noted; errors are
`{"error":"..."}`. Auth header: `Authorization: Bearer <management.token>`.

Mutation endpoints accept optional `If-Match: <config_rev>` (quoted or unquoted integer). If it
does not match the current revision, respond `409` with `{"error":"...","config_rev":<current>}`.
Omit it to allow last-writer-wins.

### `GET /api/v1/status`

```json
{
  "generated_at": "2026-12-19T08:00:00Z",
  "config_rev": 3,
  "reload_error": null,
  "restart_required": false,
  "servers": [
    { "name": "redmine", "transport": "http", "state": "up", "tools": 9,
      "latency_ms": 12, "last_ok": "2026-12-19T07:59:58Z", "last_error": null, "retry_in_s": 0 }
  ]
}
```

`servers` entries have the same shape as the gateway status snapshot; reading `/api/v1/status` is
network-free.

### `GET /api/v1/config`

```json
{ "config_rev": 3, "reload_error": null, "restart_required": false, "config": { } }
```

`config` is the raw parsed JSON document (with `${ENV}` placeholders intact).

### `PUT /api/v1/config`

Body: full raw config JSON object. Validates first; `422` on validation/env errors, `409` on
`If-Match` conflict. Returns the updated state (`config_rev`, `reload_error`, `restart_required`).

### `GET /api/v1/upstreams`

```json
{
  "config_rev": 3, "reload_error": null, "restart_required": false,
  "upstreams": [
    { "name": "redmine",
      "config": { "transport": "http", "url": "http://127.0.0.1:8888/mcp" },
      "status": { "name": "redmine", "transport": "http", "state": "up", "tools": 9,
                  "latency_ms": 12, "last_ok": "...", "last_error": null, "retry_in_s": 0 } }
  ]
}
```

### `PUT /api/v1/upstreams/{name}`

Body: one upstream object (same schema as `servers.<name>` in `config.json`). Upsert. `422` on
invalid config (no write, revision unchanged), `409` on `If-Match` conflict. Returns state.

### `DELETE /api/v1/upstreams/{name}`

Removes the upstream. `404` if absent, `422` if the resulting config is invalid (e.g. removes the
last server), `409` on conflict. Returns state.

### `POST /api/v1/upstreams/{name}/probe`

Connects if needed, ignores the schema cache, refreshes the tool list. `404` unknown upstream,
`502` dial/upstream error. Success:

```json
{ "name": "redmine", "tools": 9, "status": { "name": "redmine", "state": "up", "tools": 9, "latency_ms": 12, "last_ok": "...", "last_error": null, "retry_in_s": 0 } }
```

### `POST /api/v1/reload`

Re-reads `config.json` immediately. Returns state on success (`200`), or `422` with state + `error`
when the file fails validation (old config stays active).

### `GET /api/v1/events` (SSE)

`Content-Type: text/event-stream`. Sends `: connected` first, `: ping` every 15s, and events:

```
event: config.reloaded
data: {"type":"config.reloaded","time":"...","config_rev":4,"restart_required":false,"changes":{"added":["beta"],"changed":[],"removed":[]}}
```

```
event: config.reload_failed
data: {"type":"config.reload_failed","time":"...","config_rev":3,"error":"..."}
```

`changes` only lists names present in their diff arrays (empty arrays omitted). Events are
best-effort for slow subscribers; on reconnect the client should re-fetch `/api/v1/status`.

## 4. Errors

| Status | Meaning |
|---|---|
| `400` | malformed path/`If-Match`/body read error |
| `401` | missing or wrong admin token |
| `404` | unknown upstream / management API disabled (empty token) |
| `409` | `If-Match` revision conflict; body includes current `config_rev` |
| `422` | config/upstream validation error or failed manual reload |
| `500` | internal file/IO error |
| `502` | probe failed to reach upstream |

## 5. Upload staging (business plane)

`POST /upload/<server>?filename=<name>` (business `token`, `max_upload` cap, `upload_requires_any`
policy) stores the body in the gateway cache (platform cache dir + `mcp-gateway/uploads`) with
`upload_ttl` (default 15m), without contacting the upstream. Response `201`:

```json
{ "id": "gwup_...", "filename": "report.pdf", "size": 123, "expires_at": "..." }
```

Auth failures return `401`; unknown server/missing or invalid filename return `400`; an upstream
whose upload policy gate is disabled returns `403`; bodies over `max_upload` return `413`.

`call_tool` arguments are scanned recursively; `{"$gateway_upload": "gwup_..."}` and bare valid
`gwup_...` strings resolve through the upstream's explicit upload policy (`upload.mode`, and for
`http_upload` the required `upload.url`; see `docs/00_basic_design.md`). Expired/missing ids fail
the call. The cache is gateway-owned, so upstream idle close/restart does not invalidate staged
files.
