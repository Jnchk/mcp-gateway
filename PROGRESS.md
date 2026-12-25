# PROGRESS

Updated: 2026-12-24

## 当前状态

- **生产扶正已完成**：`home-media` 上运行的 `mcp-gateway` 已切换到 Rust 实现（`crates/mcp-gateway`），
  安装至 `~/.me/bin/mcp-gateway`，由 `systemd --user mcp-gateway.service` 管理；Go 实现及其测试/脚本已从仓库移除。
- 业务平面：`127.0.0.1:8930`（`/mcp`、`/upload/<server>`）；管理平面：`127.0.0.1:8931`（`/api/v1/*` + SSE）。
  旧 Go 兼容 `GET /status` 已移除，状态以 `GET /api/v1/status` 为准。
- 配置：`~/.config/mcp-gateway/config.json`（600）+ `~/.config/mcp-gateway/env`；`servers` 热加载，其余字段变更标记 `restart_required`。
  OpenCode 通过远程 MCP `gateway` 使用该网关。

## 已完成

- Rust 项目结构：仓库根为 Cargo workspace（`Cargo.toml`/`Cargo.lock`），所有 crate 位于 `crates/`：
  - `gateway-api`：管理 API DTO/客户端 + SSE 解析
  - `gateway-gui`：egui/eframe 状态面板（轮询、刷新、reload）
  - `gateway-core`：配置解析/校验、registry（懒连接/single-flight/backoff/空闲回收/热更新 diff）、3 个 MCP 工具、rmcp stdio/HTTP 上游适配器（rustls + ring）、管理平面（ConfigManager、热加载、`/api/v1/*`、SSE）、全新上传实现
  - `mcp-gateway`：网关二进制，支持 stdio 与 Streamable HTTP MCP 服务、MCP token 鉴权、管理监听 + 热加载、`/upload/<server>` 路由
- 全新上传实现（不兼容 Go 旧行为）：
  - `/upload/<server>?filename=...` 仅在网关平台缓存目录暂存（`upload_ttl`、`max_upload`、`upload_requires_any`、MCP token），不接触上游
  - `call_tool` 惰性递归解析 `{"$gateway_upload":"gwup_..."}` 及裸 `gwup_...` id
  - 显式 `upload.mode`：`http_upload`（必须显式配置 `upload.url`，携带上游 headers 与 `filename` query，替换返回 JSON `id`）、`inline_base64`、`inline_text`、`local_path`
  - 无 `upload_url` 遗留字段/自动推导/回退
- 管理 API v1 + 配置热加载：`config_rev`、`reload_error`、`restart_required`、`If-Match` 409、原子写保留 `${ENV}`、SSE 事件；契约见 `docs/02_management_api.md`
- 上游级 `idle_timeout`：本地 `rustwright=10m`，`tokensave` 用全局 60s
- TLS：`rustls + ring`（不再依赖 OpenSSL/native-tls），Linux 生产二进制为 musl 静态链接（stripped static-pie，约 11.3 MB）；HTTPS 自签测试通过，见 `docs/03_platform_tls.md`
- 静态构建：`rustup target add x86_64-unknown-linux-musl` + `musl-tools`，`cargo build --release --target x86_64-unknown-linux-musl -p mcp-gateway`
- 跨平台收尾（阶段 4）：`mcp-upload` 客户端平台配置目录（Linux/macOS/Windows）+ Python 单元/功能测试；CI 三平台 Rust 矩阵（Ubuntu/macOS/Windows）及 musl 静态构建；`docs/04_platform_deployment.md`、macOS launchd plist、Windows PowerShell 任务脚本
- Windows 交叉编译：Linux 上使用 `x86_64-pc-windows-gnu` 生成 `mcp-gateway.exe` 与 `gateway-gui.exe`（release GUI 为 Windows GUI subsystem，无控制台窗口），仅依赖 Windows 系统 DLL；文档见 `docs/04_platform_deployment.md`
- 审计修复（非 GUI）：热加载读锁顺序（避免并发 API 写被旧文件回滚）、失败 upstream 退避后保持 `down`、上传清理不删进行中文件、配置原子替换失败保留旧文件、`list_tools(full)` 256 KiB 上限、上传解析受 `call_timeout` 限制、清理陈旧上传临时文件、stdio 上游 stderr 加 `[server]` 前缀；每项含回归测试
- 审计修复（第二批）：GUI SSE 可取消轮询（避免重连遗留线程）、GUI/网关共用安全原子替换、上传与上游共享同一 `call_timeout` 截止时间、连接锁等待后刷新时间戳、非 UTF-8 stderr 容错、`mcp-upload` IPv6 `listen` URL、配置写入失败清理临时文件；每项含测试
- 审计修复（第三批）：并发连接失败等待者遵守 backoff、SSE 不受 120s 总超时截断、`Gateway::list_tools` 直接调用也受 256 KiB 限制、GUI worker 请求超时缩短并跳过过期更新、拒绝通配符或与 `/upload/<server>` 冲突的 `path`；每项含测试
- 依赖精简：新增 `crates/gateway-common`（共享 DTO、平台路径、原子替换 helper）；`gateway-core` 不再依赖 `gateway-api`/`ureq`，`gateway-api` 保持 re-export 兼容
- stdio stderr：单行上限 4096 字节，超长行截断并追加标记，继续消费后续行；含长行/非 UTF-8 测试
- `list_tools` 分页：翻页直到无 cursor，重复 cursor 报协议错误；新增顶层配置 `max_tool_pages`（默认 100，0 回退默认）；含配置单元测试与功能测试（跨页合并、cursor 循环、页数上限）
- 跨平台路径（阶段 2）：`gateway-api::paths` 统一平台配置/缓存目录（Linux XDG、macOS Application Support/Caches、Windows AppData/LocalAppData），网关默认配置路径与上传缓存接入；含三平台单元测试和默认配置路径功能测试
- GUI 管理页面（阶段 3）：`gateway-gui` 加入 Wayland 支持；实现跨平台连接设置（平台 `gui.json`，Unix 0600，env 覆盖）、Status / Upstreams / Config 三个页面、上游 CRUD + Probe、原始配置编辑保存、Reset/Reload、SSE 事件自动刷新；单元测试 + `gateway_api::Client` 端到端功能测试
- 文档更新：`README.md`、`AGENTS.md`、`docs/00_basic_design.md`、`docs/02_management_api.md`、`docs/03_platform_tls.md`、`docs/04_platform_deployment.md`、`skills/mcp-upload/`

## 下一步

1. 首次在 GitHub-hosted macOS/Windows/Linux(musl) 运行 CI 矩阵验证
2. 后续可选安全/分发强化：OS keychain 保存 GUI admin token、GUI 安装包
3. 本地提交按需 push 到 `origin/main`

## 验证命令

```bash
cargo check --workspace
cargo test --workspace
cargo fmt --all -- --check
```

## 注意

- `/api/v1/status` 与 `list_servers` 不得联网，只读取 registry snapshot。
- `POST /upload/<server>` 只写网关缓存，不启动/连接上游；`call_tool` 解析失败要返回清晰错误（expired/not found/无 upload 配置）。
- systemd 单元使用 `ProtectHome=read-only`，写路径通过 `ReadWritePaths=` 授予（`~/.cache`、`~/.config/mcp-gateway`、`~/.tokensave`、`~/workspace`）。
