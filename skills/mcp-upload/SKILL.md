---
name: mcp-upload
description: Stage a local file in mcp-gateway's cache and return the gateway upload id a tool call can resolve. Use when a file on this machine must reach an upstream MCP tool.
---

# mcp-upload

Neutral client for the gateway's staging route. It knows nothing about any particular upstream: `--server`
is whichever upstream name the gateway has configured.

```
POST http://<gateway>/upload/<server>?filename=<name>
Authorization: Bearer <gateway token>
Content-Type: application/octet-stream
→ 201 {"id": "gwup_...", "filename": "...", "size": 123, "expires_at": "..."}
```

The file is stored in the gateway's own cache; the upstream is **not** contacted yet. The id expires
after the gateway's `upload_ttl` (default 15 minutes). The upstream can be idle/stopped and restaged
later; calling the tool resolves the file when needed.

## Using the id in a tool call

Pass the gateway id where the tool expects the file value, either explicitly:

```json
{ "attachment": { "$gateway_upload": "gwup_..." } }
```

or as a bare `gwup_...` string. `call_tool` resolves it according
to the upstream's explicit upload policy configured in the gateway:

- `http_upload`: gateway POSTs the cached file to the configured `upload.url` and substitutes the returned id
- `inline_base64`: substitutes the base64 file content
- `inline_text`: substitutes the UTF-8 file content
- `local_path`: substitutes the cached file's absolute path

Unknown/expired ids fail the call; upload again.

## Usage

```bash
# run from the root of your mcp-gateway clone
python3 skills/mcp-upload/scripts/mcp_upload.py --server <upstream> --path FILE
```

Flags: `--server` (required), `--path` (required), `--filename`, `--url`, `--token`, `--config`,
`--timeout`, `--json` (print the whole response).

## Client config

The client reads its own platform config file (`mcp-gateway/client.json` under the user config
dir: `$XDG_CONFIG_HOME` / `~/.config` on Linux, `~/Library/Application Support` on macOS,
`%APPDATA%` on Windows), mode 600:

```json
{
  "url": "http://192.168.101.91:8930",
  "token": "<gateway token>"
}
```

That is deliberately not the gateway's `config.json`, which also lists the upstream servers and their
credentials. `url` may instead be spelled `listen` (the gateway's own key) for an already-working local
setup. An optional `servers` object restricts the `--server` names this client may send; without it the
gateway is the only judge. `--url`/`--token`/`MCP_GATEWAY_URL`/`MCP_GATEWAY_TOKEN` override the file.
Never pass `--token` on the command line: it lands in shell history.

## Requirements

- The gateway must have that upstream configured with an explicit `upload` policy, and its
  `upload_requires_any` tools must be allowed (otherwise the gateway answers 400/403 without
  contacting the upstream). `http_upload` additionally requires an explicit `upload.url`.
- The file must be non-empty. For `inline_text` the file must be valid UTF-8.
- If the upstream only exposes MCP tools without an upload mechanism, use `inline_base64`,
  `inline_text` or `local_path` (or set an `upload.url` if it has a separate upload service).

Exit codes: `0` printed an id · `2` usage/config · `3` HTTP error · `4` local file error.
