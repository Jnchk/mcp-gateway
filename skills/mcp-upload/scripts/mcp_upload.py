#!/usr/bin/env python3
"""Stage one local file in mcp-gateway's cache and print the upload id.

Neutral client: `--server` names any upstream on the gateway that accepts staged uploads. The file
is sent only to the gateway's `POST /upload/<server>` route, which stores it in the gateway cache
without contacting the upstream; the returned id is resolved later during `call_tool` according to
that upstream's upload policy. The client never talks to the upstream directly or sees its
credentials.

The client has its own platform config file (`mcp-gateway/client.json` under the user config dir:
`$XDG_CONFIG_HOME` / `~/.config` on Linux, `~/Library/Application Support` on macOS,
`%APPDATA%` on Windows), holding only what a client needs: the gateway `url` and the gateway
`token`. It never reads the gateway's own config.json, which carries the upstream credentials.

Standard library only; runs on Linux, macOS and Windows.

Exit codes: 0 ok, 2 usage/config, 3 HTTP error, 4 local file error.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from collections.abc import Mapping
from http.client import HTTPConnection, HTTPSConnection, RemoteDisconnected
from pathlib import Path
from urllib.parse import quote, urlsplit

DEFAULT_TIMEOUT = 60.0
CHUNK = 64 * 1024


def message(text: str, code: int) -> int:
    print(text, file=sys.stderr)
    return code


def config_root(
    platform_name: str | None = None,
    env: Mapping[str, str] | None = None,
    home: Path | None = None,
) -> Path:
    """Return the platform user config root (without the mcp-gateway subdir)."""
    plat = platform_name if platform_name is not None else sys.platform
    env = os.environ if env is None else env
    home_dir = home if home is not None else Path.home()
    if plat.startswith("win"):
        appdata = env.get("APPDATA")
        if appdata and appdata.strip():
            return Path(appdata).expanduser()
        return home_dir / "AppData" / "Roaming"
    if plat == "darwin":
        return home_dir / "Library" / "Application Support"
    xdg = env.get("XDG_CONFIG_HOME")
    if xdg and xdg.strip():
        return Path(xdg).expanduser()
    return home_dir / ".config"


def config_path_for(
    explicit: str | None,
    platform_name: str,
    env: Mapping[str, str],
    home: Path,
) -> Path:
    if explicit:
        return Path(explicit).expanduser()
    override = env.get("MCP_GATEWAY_CONFIG")
    if override and override.strip():
        return Path(override).expanduser()
    return config_root(platform_name, env, home) / "mcp-gateway" / "client.json"


def config_path(explicit: str | None) -> Path:
    return config_path_for(explicit, sys.platform, os.environ, Path.home())


def load_config(path: Path) -> dict:
    if not path.exists():
        raise SystemExit(message(f"upload: cannot read {path}", 2))
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError) as exc:
        raise SystemExit(message(f"upload: cannot read {path}: {exc}", 2))
    if not isinstance(data, dict):
        raise SystemExit(message(f"upload: {path} must contain a JSON object", 2))
    return data


def listen_base(cfg: dict) -> str:
    """Return http://host:port for the first listen address, preferring loopback."""
    entries = cfg.get("listen") or []
    if isinstance(entries, str):
        entries = [entries]
    candidates: list[str] = []
    for entry in entries:
        for addr in str(entry).split(","):
            addr = addr.strip()
            if addr:
                candidates.append(addr)
    for addr in candidates:
        host, _, port = addr.rpartition(":")
        if not port:
            continue
        host = host.strip("[]")
        if host in ("", "0.0.0.0", "::"):
            host = "127.0.0.1"
        elif ":" in host:
            host = f"[{host}]"
        return f"http://{host}:{port}"
    raise SystemExit(message("upload: gateway config has no usable listen address", 2))


def post(path: Path, url: str, token: str | None, filename: str, timeout: float) -> tuple[int, bytes]:
    parts = urlsplit(url)
    target = parts.path or "/"
    if parts.query:
        target += "?" + parts.query
    size = path.stat().st_size
    headers = {
        "Content-Type": "application/octet-stream",
        "Content-Length": str(size),
        "Accept": "application/json",
    }
    if token:
        headers["Authorization"] = "Bearer " + token

    last: Exception | None = None
    for attempt in (1, 2):
        conn_cls = HTTPSConnection if parts.scheme == "https" else HTTPConnection
        conn = conn_cls(parts.hostname, parts.port, timeout=timeout)
        try:
            conn.putrequest("POST", target, skip_accept_encoding=True)
            for key, value in headers.items():
                conn.putheader(key, value)
            conn.endheaders()
            with path.open("rb") as fh:
                while True:
                    chunk = fh.read(CHUNK)
                    if not chunk:
                        break
                    conn.send(chunk)
            resp = conn.getresponse()
            return resp.status, resp.read()
        except (RemoteDisconnected, ConnectionResetError, BrokenPipeError) as exc:
            last = exc
            if attempt == 2:
                raise
        finally:
            conn.close()
    raise last if last else RuntimeError("unreachable")


def main(argv: list[str] | None = None) -> int:
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(encoding="utf-8")

    ap = argparse.ArgumentParser(
        prog="mcp_upload.py",
        description="Stage a local file through mcp-gateway and print its upload id.",
    )
    ap.add_argument("--path", required=True, help="local file to upload")
    ap.add_argument("--server", required=True, help="upstream name as the gateway knows it")
    ap.add_argument("--filename", help="filename to record with the staged upload (default: the file's basename)")
    ap.add_argument("--url", help="gateway base URL, e.g. http://127.0.0.1:8930")
    ap.add_argument("--token", help="gateway token; prefer the config or MCP_GATEWAY_TOKEN")
    ap.add_argument("--config", help="path to the client config (default: platform config dir/mcp-gateway/client.json)")
    ap.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT, help="seconds (default 60)")
    ap.add_argument("--json", action="store_true", help="print the whole response object")
    args = ap.parse_args(argv)

    src = Path(args.path).expanduser()
    try:
        if not src.exists():
            return message(f"upload: no such file: {src}", 4)
        if not src.is_file():
            return message(f"upload: not a regular file: {src}", 4)
        if src.stat().st_size == 0:
            return message(f"upload: refusing to send an empty file: {src}", 4)
    except OSError as exc:
        return message(f"upload: cannot read {src}: {exc}", 4)

    cfg_file = config_path(args.config)
    cfg = load_config(cfg_file)
    servers = cfg.get("servers") or {}
    if not isinstance(servers, dict):
        return message(f"upload: {cfg_file} has no servers object", 2)
    if servers and args.server not in servers:
        known = ", ".join(sorted(servers)) or "none"
        return message(f'upload: unknown server "{args.server}" in {cfg_file}; known: {known}', 2)

    base = (args.url or os.environ.get("MCP_GATEWAY_URL") or cfg.get("url")
            or listen_base(cfg))
    token = args.token or os.environ.get("MCP_GATEWAY_TOKEN") or cfg.get("token")

    name = args.filename or src.name
    url = base.rstrip("/") + "/upload/" + quote(args.server, safe="") + "?filename=" + quote(name, safe="")

    try:
        status, body = post(src, url, token, name, args.timeout)
    except OSError as exc:
        return message(f"upload: cannot reach {urlsplit(url).netloc}: {exc}", 3)
    except Exception as exc:  # noqa: BLE001 - one line for the operator, never the token
        return message(f"upload: request failed: {exc}", 3)

    text = body.decode("utf-8", "replace").strip()
    if status < 200 or status >= 300:
        return message(f"upload: HTTP {status}: {text.splitlines()[0] if text else 'no body'}", 3)

    try:
        payload = json.loads(text)
        upload_id = payload["id"]
    except (json.JSONDecodeError, KeyError, TypeError):
        return message(f"upload: unexpected response: {text[:200]}", 3)

    if args.json:
        print(json.dumps(payload, ensure_ascii=False))
    else:
        print(upload_id)
    return 0


if __name__ == "__main__":
    sys.exit(main())
