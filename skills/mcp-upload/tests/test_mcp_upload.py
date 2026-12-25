import importlib.util
import json
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts" / "mcp_upload.py"


def load_module():
    spec = importlib.util.spec_from_file_location("mcp_upload", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


mcp_upload = load_module()


class ConfigPathTests(unittest.TestCase):
    def test_linux_uses_xdg_with_home_fallback(self):
        home = Path("/home/alice")
        self.assertEqual(
            mcp_upload.config_root("linux", {"XDG_CONFIG_HOME": "/cfg"}, home),
            Path("/cfg"),
        )
        self.assertEqual(
            mcp_upload.config_root("linux", {"XDG_CONFIG_HOME": "   "}, home),
            home / ".config",
        )
        self.assertEqual(
            mcp_upload.config_path_for(None, "linux", {}, home),
            home / ".config" / "mcp-gateway" / "client.json",
        )

    def test_macos_uses_application_support(self):
        home = Path("/Users/alice")
        self.assertEqual(
            mcp_upload.config_path_for(None, "darwin", {}, home),
            home / "Library" / "Application Support" / "mcp-gateway" / "client.json",
        )

    def test_windows_uses_appdata_or_userprofile_fallback(self):
        home = Path("C:/Users/alice")
        self.assertEqual(
            mcp_upload.config_root("win32", {"APPDATA": "C:/Users/alice/AppData/Roaming"}, home),
            Path("C:/Users/alice/AppData/Roaming"),
        )
        self.assertEqual(
            mcp_upload.config_root("win32", {}, home),
            home / "AppData" / "Roaming",
        )

    def test_listen_base_brackets_ipv6_hosts(self):
        self.assertEqual(
            mcp_upload.listen_base({"listen": ["[::1]:8930"]}),
            "http://[::1]:8930",
        )
        self.assertEqual(
            mcp_upload.listen_base({"listen": ["0.0.0.0:8930"]}),
            "http://127.0.0.1:8930",
        )

    def test_explicit_and_env_overrides(self):
        home = Path("/home/alice")
        env = {"MCP_GATEWAY_CONFIG": "/tmp/custom.json"}
        self.assertEqual(
            mcp_upload.config_path_for(None, "linux", env, home),
            Path("/tmp/custom.json"),
        )
        self.assertEqual(
            mcp_upload.config_path_for("/tmp/explicit.json", "linux", env, home),
            Path("/tmp/explicit.json"),
        )


class UploadFunctionalTests(unittest.TestCase):
    def test_script_uploads_file_and_prints_id(self):
        seen = {}

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", "0"))
                seen["path"] = self.path
                seen["auth"] = self.headers.get("Authorization")
                seen["content_type"] = self.headers.get("Content-Type")
                seen["body"] = self.rfile.read(length)
                payload = json.dumps({"id": "gwup_test", "filename": "sample.txt", "size": length}).encode()
                self.send_response(201)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, *_args):
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            with tempfile.TemporaryDirectory() as td:
                tmp = Path(td)
                src = tmp / "sample.txt"
                src.write_bytes(b"hello upload")
                cfg = tmp / "client.json"
                cfg.write_text(
                    json.dumps(
                        {
                            "url": f"http://127.0.0.1:{server.server_port}",
                            "token": "test-token",
                        }
                    ),
                    encoding="utf-8",
                )
                proc = subprocess.run(
                    [
                        sys.executable,
                        str(SCRIPT),
                        "--config",
                        str(cfg),
                        "--server",
                        "fake",
                        "--path",
                        str(src),
                    ],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(proc.stdout.strip(), "gwup_test")
                self.assertEqual(seen["path"], "/upload/fake?filename=sample.txt")
                self.assertEqual(seen["auth"], "Bearer test-token")
                self.assertEqual(seen["content_type"], "application/octet-stream")
                self.assertEqual(seen["body"], b"hello upload")
        finally:
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    unittest.main()
