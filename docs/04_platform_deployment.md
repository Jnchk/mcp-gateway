# Platform deployment (Linux, macOS, Windows)

Companion to `docs/03_platform_tls.md`. Paths follow `gateway-common::paths` (re-exported by `gateway-api::paths`):

| | Linux | macOS | Windows |
|---|---|---|---|
| Config dir | `$XDG_CONFIG_HOME/mcp-gateway` or `~/.config/mcp-gateway` | `~/Library/Application Support/mcp-gateway` | `%APPDATA%\mcp-gateway` |
| Cache/uploads | `$XDG_CACHE_HOME/mcp-gateway/uploads` or `~/.cache/mcp-gateway/uploads` | `~/Library/Caches/mcp-gateway/uploads` | `%LOCALAPPDATA%\mcp-gateway\uploads` |
| GUI settings | `<config dir>/gui.json` | `<config dir>/gui.json` | `<config dir>\gui.json` |
| Skill client config | `<config dir>/client.json` | `<config dir>/client.json` | `<config dir>\client.json` |

TLS is `rustls + ring` on all platforms; certificate roots come from the OS trust store. On Linux
the deployment binary is also statically linked against musl (see `docs/03_platform_tls.md`).

## Linux (systemd user unit)

```bash
rustup target add x86_64-unknown-linux-musl
sudo apt-get install -y musl-tools
cargo build --release --target x86_64-unknown-linux-musl -p mcp-gateway
install -Dm755 target/x86_64-unknown-linux-musl/release/mcp-gateway ~/.me/bin/mcp-gateway
install -Dm644 deploy/mcp-gateway.service ~/.config/systemd/user/mcp-gateway.service
install -Dm600 deploy/env.example ~/.config/mcp-gateway/env   # fill tokens
# config: ~/.config/mcp-gateway/config.json (600)
systemctl --user daemon-reload && systemctl --user enable --now mcp-gateway
journalctl --user -u mcp-gateway -f
```

The systemd unit grants write access with `ReadWritePaths=` for `~/.cache`,
`~/.config/mcp-gateway`, `~/.tokensave`, and `~/workspace`. Adjust those paths for your setup.

## macOS (launchd user agent)

Build with the stable Rust toolchain and Xcode command line tools (ring compiles C/assembly code):

```bash
cargo build --release -p mcp-gateway
install -Dm755 target/release/mcp-gateway ~/.me/bin/mcp-gateway
mkdir -p "$HOME/Library/Application Support/mcp-gateway"
cp config.example.json "$HOME/Library/Application Support/mcp-gateway/config.json"
chmod 600 "$HOME/Library/Application Support/mcp-gateway/config.json"
```

Install the launchd template, replacing `/Users/YOUR_USER` and the `MCP_GATEWAY_*` placeholders (or
use `launchctl setenv` for secrets), then load it:

```bash
cp deploy/macos/com.mcp-gateway.plist ~/Library/LaunchAgents/com.mcp-gateway.plist
chmod 600 ~/Library/LaunchAgents/com.mcp-gateway.plist
launchctl bootstrap gui/"$(id -u)" ~/Library/LaunchAgents/com.mcp-gateway.plist
launchctl kickstart -k gui/"$(id -u)"/com.mcp-gateway
```

Logs go to `~/Library/Logs/mcp-gateway.log` and `mcp-gateway.err.log`. Stop/remove with
`launchctl bootout gui/"$(id -u)" ~/Library/LaunchAgents/com.mcp-gateway.plist`.

## Windows (PowerShell + Scheduled Task)

Build in a Visual Studio Build Tools ("Desktop development with C++") environment:

```powershell
cargo build --release -p mcp-gateway
New-Item -ItemType Directory -Force "$env:USERPROFILE\.me\bin" | Out-Null
Copy-Item target\release\mcp-gateway.exe "$env:USERPROFILE\.me\bin\mcp-gateway.exe"
New-Item -ItemType Directory -Force "$env:APPDATA\mcp-gateway" | Out-Null
Copy-Item config.example.json "$env:APPDATA\mcp-gateway\config.json"
Copy-Item deploy\windows\run-gateway.ps1 "$env:APPDATA\mcp-gateway\run-gateway.ps1"
Copy-Item deploy\windows\install-task.ps1 "$env:APPDATA\mcp-gateway\install-task.ps1"
# create %APPDATA%\mcp-gateway\env with KEY=VALUE lines
powershell -ExecutionPolicy Bypass -File "$env:APPDATA\mcp-gateway\install-task.ps1"
```

`run-gateway.ps1` loads the `env` file into the process environment before starting the binary;
logs go to `%LOCALAPPDATA%\mcp-gateway\gateway.log`. The scheduled task runs at user logon with
restart-on-failure settings.

## Cross-compiling Windows binaries from Linux

On Debian/Ubuntu, install the MinGW-w64 GNU toolchain and Rust Windows GNU target, then build both
binaries (the Windows GUI uses the Windows subsystem in release builds, so it opens no console):

```bash
sudo apt-get install -y gcc-mingw-w64-x86-64
rustup target add x86_64-pc-windows-gnu
cargo build --release --target x86_64-pc-windows-gnu -p mcp-gateway
cargo build --release --target x86_64-pc-windows-gnu -p gateway-gui
# artifacts:
#   target/x86_64-pc-windows-gnu/release/mcp-gateway.exe
#   target/x86_64-pc-windows-gnu/release/gateway-gui.exe
```

The resulting PE binaries link only Windows system DLLs (no MinGW runtime DLLs need to be copied).

## GUI and skill client

Build the cross-platform GUI with `cargo build --release -p gateway-gui`; it uses X11 + Wayland
on Linux and native windowing on macOS/Windows. Connection settings live in `gui.json` under the
platform config dir; environment variables `MCP_GATEWAY_MANAGEMENT_URL` /
`MCP_GATEWAY_ADMIN_TOKEN` override them at startup.

The `mcp-upload` skill client reads `client.json` from the same platform config dir (or
`--config` / `MCP_GATEWAY_CONFIG`). Python tests live in `skills/mcp-upload/tests/`:

```bash
python3 -m unittest discover -s skills/mcp-upload/tests -v
```

## Verification

Local/CI checks on Linux:

```bash
cargo check --workspace
cargo test --workspace
cargo build --release --target x86_64-unknown-linux-musl -p mcp-gateway
python3 -m unittest discover -s skills/mcp-upload/tests -v
```

The CI workflow runs `cargo check/test --workspace` on Ubuntu, macOS, and Windows, the musl static
build on Ubuntu, and the Python skill tests on Ubuntu.
