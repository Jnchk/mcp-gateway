# PROGRESS

Updated: 2026-12-19

## 已完成

- Go 网关修复：`upload_url` env 展开、`list_tools` call_timeout、上传字节/query 处理、插件停轮询竞态
- 双平面上线：业务 `127.0.0.1:8930`（`/mcp`、`/upload`、兼容 `/status`），管理 `127.0.0.1:8931`（`/api/v1/*`）
- 管理 API v1 + 配置热加载：`config_rev`、`reload_error`、`restart_required`、`If-Match` 409、原子写保留 `${ENV}`、SSE 事件；契约见 `docs/02_management_api.md`
- 上游级 `idle_timeout`：本地 `rustwright=10m`，`tokensave` 用全局 60s
- 移除 `plugin/`、`web/`、`docs/01_tui_design.md` 及 CI/文档引用
- 本地部署：`~/.me/bin/mcp-gateway`，`systemd --user mcp-gateway.service` active；OpenCode 已切换为远程 MCP `gateway`
- Rust workspace（`rust/`）：
  - 工具链位于 `~/.me/share/rust`（由 `~/.me/bashrc` 导出）
  - `gateway-api`：管理 API DTO/客户端/SSE 解析 + 测试
  - `gateway-gui`：egui/eframe 基础状态面板（轮询、刷新、reload）
  - `gateway-core`：配置解析/校验/env 展开/默认值，对齐 Go
  - `mcp-gateway`：Rust CLI 配置加载外壳（未部署）

## 下一步

1. `gateway-core`：上游 registry（懒连接、single-flight、backoff、空闲回收、热更新 diff）
2. `gateway-core` + `mcp-gateway`：3 个 MCP 工具、stdio/HTTP 上游客户端与服务端、透传/截断/catalog 预算
3. Rust 管理平面：热加载、`/api/v1/*`、SSE，对齐 `docs/02_management_api.md`
4. `gateway-gui`：事件流更新、上游 CRUD、probe、reload、配置编辑
5. 通过黑盒/功能测试与 Go 版双跑验证后，再决定是否替换部署

## 验证命令

```bash
go test -race ./... && go vet ./... && gofmt -w .

cd rust
cargo test -p gateway-api -p gateway-core
cargo check --workspace
```

## 注意

- 线上仍只运行 Go 网关；Rust 网关开发中，不部署。
- `main` 本地领先 `origin/main`，尚未 push。
