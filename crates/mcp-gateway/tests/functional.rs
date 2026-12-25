use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderName, HeaderValue};
use axum::routing::post;
use axum::Router;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientConfig, ContentBlock, ErrorData,
    Implementation, JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::transport::{
    StreamableHttpClientTransport, TokioChildProcess,
};
use rmcp::{RoleServer, ServerHandler, ServiceExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn fake_tool() -> Tool {
    Tool::new(
        "echo",
        "Echo arguments as JSON",
        json!({
            "type": "object",
            "properties": {"x": {}},
            "additionalProperties": true
        })
        .as_object()
        .unwrap()
        .clone(),
    )
}

#[derive(Clone)]
struct FakeUpstream;

impl ServerHandler for FakeUpstream {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("fake-upstream", "0.1"))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(vec![fake_tool()]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let text = serde_json::to_string(&args).unwrap_or_default();
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
    }
}

async fn start_http_upstream<S>(
    upstream: S,
) -> Result<(String, CancellationToken, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>>
where
    S: ServerHandler + Clone + Send + Sync + 'static,
{
    let ct = CancellationToken::new();
    let service: StreamableHttpService<S, LocalSessionManager> =
        StreamableHttpService::new(
            move || Ok(upstream.clone()),
            Default::default(),
            StreamableHttpServerConfig::default()
                .with_json_response(true)
                .with_cancellation_token(ct.child_token()),
        );
    let router = Router::new().route_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let ct2 = ct.clone();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, router)
            .with_graceful_shutdown(async move { ct2.cancelled_owned().await })
            .await;
    });
    Ok((format!("http://{addr}/mcp"), ct, handle))
}

async fn start_fake_upstream() -> Result<(String, CancellationToken, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
    start_http_upstream(FakeUpstream).await
}

#[derive(Clone, Copy)]
enum PaginationMode {
    TwoPages,
    CursorLoop,
}

#[derive(Clone)]
struct PagedUpstream {
    mode: PaginationMode,
}

fn paged_tool(name: &str) -> Tool {
    Tool::new(
        name.to_string(),
        "Paged test tool",
        json!({"type": "object", "properties": {}})
            .as_object()
            .unwrap()
            .clone(),
    )
}

impl ServerHandler for PagedUpstream {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("paged-upstream", "0.1"))
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let cursor = request.and_then(|p| p.cursor);
        let (tools, next) = match (self.mode, cursor.as_deref()) {
            (PaginationMode::TwoPages, None) => {
                (vec![paged_tool("page1")], Some("cursor-1".to_string()))
            }
            (PaginationMode::TwoPages, Some("cursor-1")) => {
                (vec![paged_tool("page2")], None)
            }
            (PaginationMode::TwoPages, Some(_)) => (vec![], None),
            (PaginationMode::CursorLoop, None) => {
                (vec![paged_tool("page1")], Some("loop".to_string()))
            }
            (PaginationMode::CursorLoop, Some(_)) => {
                (vec![paged_tool("page2")], Some("loop".to_string()))
            }
        };
        let mut result = ListToolsResult::with_all_items(tools);
        result.next_cursor = next;
        Ok(result)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let text = serde_json::to_string(&args).unwrap_or_default();
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]).into())
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "mcp-gateway-rs-test-{}-{}-{id}",
        std::process::id(),
        tag
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn free_port() -> u16 {
    // Reserve unique candidate ports per process so parallel tests cannot be
    // handed the same ephemeral port after another test drops its listener.
    static NEXT_PORT: AtomicU16 = AtomicU16::new(42000);
    for _ in 0..1000 {
        let port = NEXT_PORT.fetch_add(1, Ordering::Relaxed);
        if port < 60000 && std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    let ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    ln.local_addr().unwrap().port()
}

fn write_config(dir: &PathBuf, listen: &str, upstream_url: &str, token: &str) -> PathBuf {
    let cfg = json!({
        "listen": [listen],
        "path": "/mcp",
        "token": token,
        "servers": {
            "fake": {
                "transport": "http",
                "url": upstream_url
            }
        }
    });
    let path = dir.join("config.json");
    std::fs::write(&path, serde_json::to_vec_pretty(&cfg).unwrap()).unwrap();
    path
}

async fn wait_port(addr: std::net::SocketAddr) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("gateway at {addr} never started listening"));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn http_transport(token: &str, url: String) -> StreamableHttpClientTransportConfig {
    let mut headers = HashMap::new();
    headers.insert(
        HeaderName::from_static("authorization"),
        HeaderValue::from_str(&format!("Bearer {token}")).expect("valid header"),
    );
    StreamableHttpClientTransportConfig::with_uri(url).custom_headers(headers)
}

async fn assert_gateway_tools(client: &rmcp::service::RunningService<rmcp::RoleClient, ClientConfig>) -> Result<(), Box<dyn std::error::Error>> {
    let tools = client.list_all_tools().await?;
    let mut names: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
    names.sort();
    assert_eq!(names, vec!["call_tool", "list_servers", "list_tools"]);

    let args: JsonObject = serde_json::from_value(json!({
        "server": "fake", "tool": "echo", "arguments": {"x": 1, "text": "hi"}
    }))?;
    let res = client
        .call_tool(CallToolRequestParams::new("call_tool").with_arguments(args))
        .await?;
    assert_eq!(res.is_error, Some(false));
    let text = res.content[0].as_text().expect("text content");
    let parsed: Value = serde_json::from_str(&text.text)?;
    assert_eq!(parsed, json!({"text": "hi", "x": 1}));

    let res = client
        .call_tool(CallToolRequestParams::new("list_servers"))
        .await?;
    let text = res.content[0].as_text().expect("text content");
    assert!(text.text.contains("fake | http | up"), "list_servers: {}", text.text);
    Ok(())
}

async fn spawn_gateway(
    dir: &std::path::Path,
    cfg: Value,
) -> Result<
    (
        tokio::process::Child,
        std::net::SocketAddr,
        std::net::SocketAddr,
    ),
    Box<dyn std::error::Error>,
> {
    let cfg_path = dir.join("config.json");
    std::fs::write(&cfg_path, serde_json::to_vec_pretty(&cfg)?)?;
    let business_addr: std::net::SocketAddr = cfg["listen"][0]
        .as_str()
        .ok_or("missing listen")?
        .parse()?;
    let mgmt_addr: std::net::SocketAddr = cfg["management"]["listen"][0]
        .as_str()
        .ok_or("missing management listen")?
        .parse()?;
    let child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mcp-gateway"))
        .arg("--config")
        .arg(&cfg_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    wait_port(business_addr).await?;
    wait_port(mgmt_addr).await?;
    Ok((child, business_addr, mgmt_addr))
}

#[tokio::test]
async fn list_tools_follows_pagination_and_detects_cursor_loops() -> Result<(), Box<dyn std::error::Error>> {
    gateway_core::install_crypto_provider();
    let (paged_url, paged_ct, paged_handle) =
        start_http_upstream(PagedUpstream { mode: PaginationMode::TwoPages }).await?;
    let (loop_url, loop_ct, loop_handle) =
        start_http_upstream(PagedUpstream { mode: PaginationMode::CursorLoop }).await?;
    let dir = temp_dir("pagination");
    let business_port = free_port();
    let mgmt_port = free_port();
    let cfg = json!({
        "listen": [format!("127.0.0.1:{business_port}")],
        "path": "/mcp",
        "token": "mcp-secret",
        "max_tool_pages": 100,
        "management": {
            "listen": [format!("127.0.0.1:{mgmt_port}")],
            "token": "admin-secret"
        },
        "servers": {
            "paged": {"transport": "http", "url": paged_url},
            "loop": {"transport": "http", "url": loop_url}
        }
    });
    let (mut child, _business, mgmt_addr) = spawn_gateway(&dir, cfg).await?;
    let http = reqwest::Client::builder().no_proxy().build()?;
    let api = format!("http://{mgmt_addr}/api/v1");

    let probe = http
        .post(format!("{api}/upstreams/paged/probe"))
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?;
    assert_eq!(probe.status(), 200);
    let body: Value = probe.json().await?;
    assert_eq!(body["tools"], 2);

    let loop_resp = http
        .post(format!("{api}/upstreams/loop/probe"))
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?;
    assert_eq!(loop_resp.status(), 502);
    let body: Value = loop_resp.json().await?;
    assert!(
        body["error"]
            .as_str()
            .unwrap_or("")
            .contains("repeated tool-list cursor"),
        "body: {body}"
    );

    let _ = child.kill().await;
    let _ = child.wait().await;
    paged_ct.cancel();
    loop_ct.cancel();
    let _ = paged_handle.await;
    let _ = loop_handle.await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn list_tools_respects_max_tool_pages() -> Result<(), Box<dyn std::error::Error>> {
    gateway_core::install_crypto_provider();
    let (paged_url, paged_ct, paged_handle) =
        start_http_upstream(PagedUpstream { mode: PaginationMode::TwoPages }).await?;
    let dir = temp_dir("max-tool-pages");
    let business_port = free_port();
    let mgmt_port = free_port();
    let cfg = json!({
        "listen": [format!("127.0.0.1:{business_port}")],
        "path": "/mcp",
        "token": "mcp-secret",
        "max_tool_pages": 1,
        "management": {
            "listen": [format!("127.0.0.1:{mgmt_port}")],
            "token": "admin-secret"
        },
        "servers": {
            "paged": {"transport": "http", "url": paged_url}
        }
    });
    let (mut child, _business, mgmt_addr) = spawn_gateway(&dir, cfg).await?;
    let http = reqwest::Client::builder().no_proxy().build()?;
    let api = format!("http://{mgmt_addr}/api/v1");
    let resp = http
        .post(format!("{api}/upstreams/paged/probe"))
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?;
    assert_eq!(resp.status(), 502);
    let body: Value = resp.json().await?;
    let err = body["error"].as_str().unwrap_or("");
    assert!(err.contains("max_tool_pages=1"), "body: {body}");

    let _ = child.kill().await;
    let _ = child.wait().await;
    paged_ct.cancel();
    let _ = paged_handle.await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn binary_uses_platform_default_config_path() -> Result<(), Box<dyn std::error::Error>> {
    gateway_core::install_crypto_provider();
    let (upstream_url, upstream_ct, upstream_handle) = start_fake_upstream().await?;
    let dir = temp_dir("default-path");
    let business_port = free_port();
    let mgmt_port = free_port();
    let business_addr: std::net::SocketAddr = format!("127.0.0.1:{business_port}").parse()?;
    let mgmt_addr: std::net::SocketAddr = format!("127.0.0.1:{mgmt_port}").parse()?;
    let cfg_path = if cfg!(target_os = "macos") {
        dir.join("Library/Application Support/mcp-gateway/config.json")
    } else {
        dir.join("mcp-gateway/config.json")
    };
    if let Some(parent) = cfg_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let cfg = json!({
        "listen": [format!("127.0.0.1:{business_port}")],
        "path": "/mcp",
        "token": "mcp-secret",
        "management": {
            "listen": [format!("127.0.0.1:{mgmt_port}")],
            "token": "admin-secret"
        },
        "servers": {
            "fake": {"transport": "http", "url": upstream_url}
        }
    });
    std::fs::write(&cfg_path, serde_json::to_vec_pretty(&cfg)?)?;

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mcp-gateway"))
        .env("HOME", &dir)
        .env("XDG_CONFIG_HOME", &dir)
        .env("XDG_CACHE_HOME", &dir)
        .env("APPDATA", &dir)
        .env("LOCALAPPDATA", &dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    wait_port(business_addr).await?;
    wait_port(mgmt_addr).await?;

    let http = reqwest::Client::builder().no_proxy().build()?;
    let resp = http
        .get(format!("http://{mgmt_addr}/api/v1/status"))
        .bearer_auth("admin-secret")
        .send()
        .await?;
    assert_eq!(resp.status(), 200);
    let status: Value = resp.json().await?;
    assert_eq!(status["config_rev"], 1);
    assert_eq!(status["servers"][0]["name"], "fake");

    let _ = child.kill().await;
    let _ = child.wait().await;
    upstream_ct.cancel();
    let _ = upstream_handle.await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn http_and_stdio_gateway_serve_mcp_with_auth() -> Result<(), Box<dyn std::error::Error>> {
    gateway_core::install_crypto_provider();
    let (upstream_url, upstream_ct, upstream_handle) = start_fake_upstream().await?;
    let dir = temp_dir("mcp");
    let port = free_port();
    let listen = format!("127.0.0.1:{port}");
    let cfg_path = write_config(&dir, &listen, &upstream_url, "test-token");
    let gateway_addr: std::net::SocketAddr = listen.parse()?;

    // HTTP gateway mode.
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mcp-gateway"))
        .arg("--config")
        .arg(&cfg_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    wait_port(gateway_addr).await?;

    // Missing token must be rejected before the MCP handshake.
    {
        let mut stream = tokio::net::TcpStream::connect(gateway_addr).await?;
        stream
            .write_all(
                b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        let text = String::from_utf8_lossy(&response);
        assert!(text.starts_with("HTTP/1.1 401"), "auth response: {text}");
    }

    let transport = StreamableHttpClientTransport::from_config(http_transport(
        "test-token",
        format!("http://{gateway_addr}/mcp"),
    ));
    let client = ClientConfig::default().serve(transport).await?;
    assert_gateway_tools(&client).await?;
    let _ = client.cancel().await;
    let _ = child.kill().await;
    let _ = child.wait().await;

    // stdio gateway mode.
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_mcp-gateway"));
    cmd.arg("--config").arg(&cfg_path).arg("--stdio");
    let transport = TokioChildProcess::new(cmd)?;
    let stdio_client = ClientConfig::default().serve(transport).await?;
    assert_gateway_tools(&stdio_client).await?;
    let _ = stdio_client.cancel().await;

    upstream_ct.cancel();
    let _ = upstream_handle.await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

async fn wait_until<F, Fut>(mut check: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if check().await {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

fn atomic_write(path: &std::path::Path, data: &[u8]) {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, data).unwrap();
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(path);
        std::fs::rename(&tmp, path).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_api_client_end_to_end() -> Result<(), Box<dyn std::error::Error>> {
    gateway_core::install_crypto_provider();
    let (upstream_url, upstream_ct, upstream_handle) = start_fake_upstream().await?;
    let dir = temp_dir("api-client");
    let business_port = free_port();
    let mgmt_port = free_port();
    let business_addr: std::net::SocketAddr = format!("127.0.0.1:{business_port}").parse()?;
    let mgmt_addr: std::net::SocketAddr = format!("127.0.0.1:{mgmt_port}").parse()?;
    let cfg = json!({
        "listen": [format!("127.0.0.1:{business_port}")],
        "path": "/mcp",
        "token": "mcp-secret",
        "management": {
            "listen": [format!("127.0.0.1:{mgmt_port}")],
            "token": "admin-secret"
        },
        "servers": {
            "fake": {"transport": "http", "url": upstream_url}
        }
    });
    let cfg_path = dir.join("config.json");
    std::fs::write(&cfg_path, serde_json::to_vec_pretty(&cfg)?)?;
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mcp-gateway"))
        .arg("--config")
        .arg(&cfg_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    wait_port(business_addr).await?;
    wait_port(mgmt_addr).await?;

    let api = format!("http://{mgmt_addr}");
    let client = gateway_api::Client::new(&api, "admin-secret")?;
    let status = client.status()?;
    assert_eq!(status.config_rev, 1);
    assert_eq!(status.servers.len(), 1);
    assert_eq!(status.servers[0].name, "fake");

    let config = client.config()?;
    assert_eq!(config.state.config_rev, 1);
    assert!(config.config.get("servers").is_some());

    let upstreams = client.upstreams()?;
    assert_eq!(upstreams.upstreams.len(), 1);
    assert_eq!(upstreams.upstreams[0].name, "fake");

    let probe = client.probe("fake")?;
    assert_eq!(probe.name, "fake");
    assert_eq!(probe.tools, 1);
    assert_eq!(probe.status.state.as_str(), "up");

    let state = client.put_upstream(
        "extra",
        &json!({"transport": "http", "url": "http://127.0.0.1:1/mcp"}),
        Some(1),
    )?;
    assert_eq!(state.config_rev, 2);
    let names: Vec<String> = client
        .upstreams()?
        .upstreams
        .into_iter()
        .map(|u| u.name)
        .collect();
    assert!(names.contains(&"extra".to_string()));
    assert!(names.contains(&"fake".to_string()));

    let state = client.delete_upstream("extra", Some(2))?;
    assert_eq!(state.config_rev, 3);
    let state = client.reload()?;
    assert_eq!(state.config_rev, 3);

    let conflict = client.delete_upstream("fake", Some(1)).unwrap_err();
    assert_eq!(conflict.status(), Some(409));
    let unauthorized = gateway_api::Client::new(&api, "wrong-token")?;
    assert_eq!(unauthorized.status().unwrap_err().status(), Some(401));

    let _ = child.kill().await;
    let _ = child.wait().await;
    upstream_ct.cancel();
    let _ = upstream_handle.await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn management_api_hot_reload_and_sse() -> Result<(), Box<dyn std::error::Error>> {
    gateway_core::install_crypto_provider();
    let (upstream_url, upstream_ct, upstream_handle) = start_fake_upstream().await?;
    let dir = temp_dir("mgmt");
    let business_port = free_port();
    let mgmt_port = free_port();
    let business_listen = format!("127.0.0.1:{business_port}");
    let mgmt_listen = format!("127.0.0.1:{mgmt_port}");
    let raw_cfg = format!(
        r#"{{
          "listen": ["{business_listen}"],
          "path": "/mcp",
          "token": "${{TEST_GATEWAY_TOKEN}}",
          "management": {{"listen": ["{mgmt_listen}"], "token": "${{TEST_ADMIN_TOKEN}}"}},
          "upload_ttl": "15m",
          "servers": {{"fake": {{"transport": "http", "url": "{upstream_url}"}}}}
        }}"#
    );
    let cfg_path = dir.join("config.json");
    std::fs::write(&cfg_path, &raw_cfg)?;
    let business_addr: std::net::SocketAddr = business_listen.parse()?;
    let mgmt_addr: std::net::SocketAddr = mgmt_listen.parse()?;

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_mcp-gateway"))
        .arg("--config")
        .arg(&cfg_path)
        .env("TEST_GATEWAY_TOKEN", "mcp-secret")
        .env("TEST_ADMIN_TOKEN", "admin-secret")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    wait_port(business_addr).await?;
    wait_port(mgmt_addr).await?;

    let http = reqwest::Client::builder().no_proxy().build()?;
    let api = format!("http://{mgmt_addr}/api/v1");
    let status_url = format!("{api}/status");
    let config_url = format!("{api}/config");
    let upstreams_url = format!("{api}/upstreams");

    // Management auth and plane separation.
    assert_eq!(http.get(&status_url).send().await?.status(), 401);
    assert_eq!(
        http.get(&status_url)
            .header("Authorization", "Bearer wrong")
            .send()
            .await?
            .status(),
        401
    );
    assert_eq!(
        http.get(&status_url)
            .header("Authorization", "Bearer mcp-secret")
            .send()
            .await?
            .status(),
        401
    );
    {
        let mut stream = tokio::net::TcpStream::connect(business_addr).await?;
        stream
            .write_all(
                b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer admin-secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        let text = String::from_utf8_lossy(&response);
        assert!(text.starts_with("HTTP/1.1 401"), "admin token on MCP: {text}");
    }

    let status: Value = http
        .get(&status_url)
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(status["config_rev"], 1);
    assert!(status["reload_error"].is_null());
    assert_eq!(status["restart_required"], false);
    assert_eq!(status["servers"][0]["name"], "fake");

    let cfg_view: Value = http
        .get(&config_url)
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(cfg_view["config_rev"], 1);
    let cfg_raw = cfg_view["config"].to_string();
    assert!(cfg_raw.contains("${TEST_GATEWAY_TOKEN}"), "raw config: {cfg_raw}");
    assert!(cfg_raw.contains("${TEST_ADMIN_TOKEN}"));
    assert!(!cfg_raw.contains("mcp-secret") && !cfg_raw.contains("admin-secret"));

    // API upstream upsert with If-Match and conflict.
    let put_extra = http
        .put(format!("{api}/upstreams/extra"))
        .header("Authorization", "Bearer admin-secret")
        .header("If-Match", "1")
        .json(&json!({"transport":"http","url":"http://127.0.0.1:1/mcp"}))
        .send()
        .await?;
    assert_eq!(put_extra.status(), 200);
    let body: Value = put_extra.json().await?;
    assert_eq!(body["config_rev"], 2);
    let conflict = http
        .put(format!("{api}/upstreams/stale"))
        .header("Authorization", "Bearer admin-secret")
        .header("If-Match", "1")
        .json(&json!({"transport":"http","url":"http://127.0.0.1:2/mcp"}))
        .send()
        .await?;
    assert_eq!(conflict.status(), 409);
    let conflict_body: Value = conflict.json().await?;
    assert_eq!(conflict_body["config_rev"], 2);
    let invalid = http
        .put(format!("{api}/upstreams/bad"))
        .header("Authorization", "Bearer admin-secret")
        .json(&json!({"transport":"bogus"}))
        .send()
        .await?;
    assert_eq!(invalid.status(), 422);
    let upstreams: Value = http
        .get(&upstreams_url)
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(upstreams["config_rev"], 2);
    let names: Vec<String> = upstreams["upstreams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec!["extra", "fake"]);

    // Probe through the management API.
    let probe: Value = http
        .post(format!("{api}/upstreams/fake/probe"))
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(probe["name"], "fake");
    assert_eq!(probe["tools"], 1);
    assert_eq!(probe["status"]["state"], "up");

    let deleted = http
        .delete(format!("{api}/upstreams/extra"))
        .header("Authorization", "Bearer admin-secret")
        .header("If-Match", "2")
        .send()
        .await?;
    assert_eq!(deleted.status(), 200);
    let body: Value = deleted.json().await?;
    assert_eq!(body["config_rev"], 3);

    // SSE: subscribe first, then edit config on disk and expect an event.
    let mut sse = http
        .get(format!("{api}/events"))
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?;
    assert_eq!(sse.status(), 200);
    assert!(sse
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .starts_with("text/event-stream"));
    let mut first = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !String::from_utf8_lossy(&first).contains(": connected") {
        let chunk = tokio::time::timeout_at(deadline, sse.chunk())
            .await
            .map_err(|_| "no SSE connected line")??
            .ok_or("SSE stream closed")?;
        first.extend_from_slice(&chunk);
    }

    let doc: Value = serde_json::from_str(&raw_cfg)?;
    let mut doc = doc;
    doc["servers"]["agent"] = json!({"transport":"http","url":"http://127.0.0.1:3/mcp"});
    let v4 = serde_json::to_vec_pretty(&doc)?;
    atomic_write(&cfg_path, &v4);
    let mut event_text = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !String::from_utf8_lossy(&event_text)
        .contains("\"type\":\"config.reloaded\"")
    {
        let chunk = tokio::time::timeout_at(deadline, sse.chunk())
            .await
            .map_err(|_| "no config.reloaded SSE event")??
            .ok_or("SSE stream closed before config.reloaded")?;
        event_text.extend_from_slice(&chunk);
    }
    let text = String::from_utf8_lossy(&event_text);
    assert!(text.contains("event: config.reloaded"), "event stream: {text}");
    assert!(text.contains("\"config_rev\":4"), "event stream: {text}");
    assert!(text.contains("\"added\":[\"agent\"]"), "event stream: {text}");

    let status: Value = http
        .get(&status_url)
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(status["config_rev"], 4);
    assert!(status
        .get("servers")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .any(|s| s["name"] == "agent"));

    // Invalid direct edit keeps old config and exposes reload_error.
    atomic_write(&cfg_path, br#"{"servers":{"a":{"transport":"bogus"}}}"#);
    assert!(
        wait_until(|| async {
            let Ok(resp) = http
                .get(&status_url)
                .header("Authorization", "Bearer admin-secret")
                .send()
                .await
            else {
                return false;
            };
            let Ok(v) = resp.json::<Value>().await else {
                return false;
            };
            v["reload_error"].is_string() && v["config_rev"] == 4
        })
        .await,
        "reload_error was not observed"
    );
    let status: Value = http
        .get(&status_url)
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(status["config_rev"], 4);
    assert!(status["servers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|s| s["name"] == "agent"));

    // Manual reload error returns 422 with state; fixing the file recovers.
    let bad_reload = http
        .post(format!("{api}/reload"))
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?;
    assert_eq!(bad_reload.status(), 422);
    let bad_body: Value = bad_reload.json().await?;
    assert!(bad_body["error"].is_string());
    assert_eq!(bad_body["config_rev"], 4);

    atomic_write(&cfg_path, &v4);
    assert!(
        wait_until(|| async {
            let Ok(resp) = http
                .get(&status_url)
                .header("Authorization", "Bearer admin-secret")
                .send()
                .await
            else {
                return false;
            };
            let Ok(v) = resp.json::<Value>().await else {
                return false;
            };
            v["reload_error"].is_null() && v["config_rev"] == 5
        })
        .await,
        "recovered config was not reloaded"
    );

    let _ = child.kill().await;
    let _ = child.wait().await;
    upstream_ct.cancel();
    let _ = upstream_handle.await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

async fn call_gateway_echo(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ClientConfig>,
    server: &str,
    arguments: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let params: JsonObject = serde_json::from_value(json!({
        "server": server,
        "tool": "echo",
        "arguments": arguments
    }))?;
    let res = client
        .call_tool(CallToolRequestParams::new("call_tool").with_arguments(params))
        .await?;
    assert_ne!(res.is_error, Some(true), "gateway tool error: {:?}", res.content);
    let text = res.content[0]
        .as_text()
        .ok_or("gateway result had no text")?;
    Ok(serde_json::from_str(&text.text)?)
}

async fn put_fake_upstream(
    http: &reqwest::Client,
    api: &str,
    upstream_url: &str,
    policy: Value,
    headers: Option<Value>,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut cfg = json!({
        "transport": "http",
        "url": upstream_url,
        "upload": policy,
        "allow": ["echo"],
        "upload_requires_any": ["echo"]
    });
    if let Some(headers) = headers {
        cfg["headers"] = headers;
    }
    let resp = http
        .put(format!("{api}/upstreams/fake"))
        .header("Authorization", "Bearer admin-secret")
        .json(&cfg)
        .send()
        .await?;
    assert_eq!(resp.status(), 200, "put fake upstream: {:?}", resp.text().await?);
    Ok(())
}

#[derive(Clone)]
struct UploadSeen(Arc<Mutex<Vec<(String, String, String, Vec<u8>)>>>);

async fn fake_upload_http(
    axum::extract::State(seen): axum::extract::State<UploadSeen>,
    axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::Json<Value> {
    seen.0.lock().unwrap().push((
        uri.to_string(),
        headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string(),
        headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string(),
        body.to_vec(),
    ));
    axum::Json(json!({"id": "up-42"}))
}

#[tokio::test]
async fn upload_cache_and_lazy_resolution_modes() -> Result<(), Box<dyn std::error::Error>> {
    gateway_core::install_crypto_provider();
    let (upstream_url, upstream_ct, upstream_handle) = start_fake_upstream().await?;
    let dir = temp_dir("upload");
    let business_port = free_port();
    let mgmt_port = free_port();
    let business_addr: std::net::SocketAddr = format!("127.0.0.1:{business_port}").parse()?;
    let mgmt_addr: std::net::SocketAddr = format!("127.0.0.1:{mgmt_port}").parse()?;
    let cfg = json!({
        "listen": [format!("127.0.0.1:{business_port}")],
        "path": "/mcp",
        "token": "mcp-secret",
        "upload_ttl": "15m",
        "management": {
            "listen": [format!("127.0.0.1:{mgmt_port}")],
            "token": "admin-secret"
        },
        "servers": {
            "fake": {
                "transport": "http",
                "url": upstream_url,
                "upload": {"mode": "inline_base64"},
                "allow": ["echo"],
                "upload_requires_any": ["echo"]
            }
        }
    });
    let cfg_path = dir.join("config.json");
    std::fs::write(&cfg_path, serde_json::to_vec_pretty(&cfg)?)?;

    let mut child_cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_mcp-gateway"));
    child_cmd
        .arg("--config")
        .arg(&cfg_path)
        .env("HOME", &dir)
        .env("XDG_CACHE_HOME", &dir)
        .env("LOCALAPPDATA", &dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true);
    let mut child = child_cmd.spawn()?;
    wait_port(business_addr).await?;
    wait_port(mgmt_addr).await?;

    let http = reqwest::Client::builder().no_proxy().build()?;
    let upload_url = format!("http://{business_addr}/upload/fake");
    let api = format!("http://{mgmt_addr}/api/v1");
    let status_url = format!("{api}/status");

    // Auth still applies to /upload.
    let unauth = http
        .post(format!("{upload_url}?filename=x.bin"))
        .body("x")
        .send()
        .await?;
    assert_eq!(unauth.status(), 401);

    // inline_base64: upload stores locally and does not connect the upstream.
    let staged: Value = http
        .post(format!("{upload_url}?filename=report.bin"))
        .header("Authorization", "Bearer mcp-secret")
        .body("hello upload")
        .send()
        .await?
        .json()
        .await?;
    let id = staged["id"].as_str().ok_or("missing id")?.to_string();
    assert!(id.starts_with("gwup_"));
    assert_eq!(staged["filename"], "report.bin");
    assert_eq!(staged["size"], 12);
    assert!(staged["expires_at"].is_string());
    let cache_root = if cfg!(target_os = "macos") {
        dir.join("Library").join("Caches")
    } else {
        dir.clone()
    };
    let cache_file = cache_root
        .join("mcp-gateway")
        .join("uploads")
        .join(format!("{id}.bin"));
    assert_eq!(std::fs::read(&cache_file)?, b"hello upload");
    let status: Value = http
        .get(&status_url)
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(status["servers"][0]["state"], "unknown");

    let transport = StreamableHttpClientTransport::from_config(http_transport(
        "mcp-secret",
        format!("http://{business_addr}/mcp"),
    ));
    let client = ClientConfig::default().serve(transport).await?;
    let echo = call_gateway_echo(
        &client,
        "fake",
        json!({"file": {"$gateway_upload": id}, "copy": id}),
    )
    .await?;
    assert_eq!(echo["file"], "aGVsbG8gdXBsb2Fk");
    assert_eq!(echo["copy"], "aGVsbG8gdXBsb2Fk");
    let status: Value = http
        .get(&status_url)
        .header("Authorization", "Bearer admin-secret")
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(status["servers"][0]["state"], "up");

    // inline_text.
    put_fake_upstream(
        &http,
        &api,
        &upstream_url,
        json!({"mode": "inline_text"}),
        None,
    )
    .await?;
    let staged: Value = http
        .post(format!("{upload_url}?filename=note.txt"))
        .header("Authorization", "Bearer mcp-secret")
        .body("你好 upload".as_bytes().to_vec())
        .send()
        .await?
        .json()
        .await?;
    let echo = call_gateway_echo(
        &client,
        "fake",
        json!({"file": {"$gateway_upload": staged["id"]}}),
    )
    .await?;
    assert_eq!(echo["file"], "你好 upload");

    // local_path.
    put_fake_upstream(
        &http,
        &api,
        &upstream_url,
        json!({"mode": "local_path"}),
        None,
    )
    .await?;
    let staged: Value = http
        .post(format!("{upload_url}?filename=local.bin"))
        .header("Authorization", "Bearer mcp-secret")
        .body("local-bytes")
        .send()
        .await?
        .json()
        .await?;
    let echo = call_gateway_echo(
        &client,
        "fake",
        json!({"file": {"$gateway_upload": staged["id"]}}),
    )
    .await?;
    let path = echo["file"].as_str().ok_or("missing path")?;
    assert!(std::path::Path::new(path).is_absolute());
    assert_eq!(std::fs::read(path)?, b"local-bytes");

    // http_upload: deferred until call_tool; headers/query/body forwarded.
    let seen = UploadSeen(Arc::new(Mutex::new(Vec::new())));
    let upload_app = Router::new()
        .route("/upload", post(fake_upload_http))
        .with_state(seen.clone());
    let upload_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let upload_addr = upload_listener.local_addr()?;
    let upload_handle = tokio::spawn(async move {
        let _ = axum::serve(upload_listener, upload_app).await;
    });
    put_fake_upstream(
        &http,
        &api,
        &upstream_url,
        json!({"mode": "http_upload", "url": format!("http://{upload_addr}/upload?tenant=a")}),
        Some(json!({"Authorization": "Bearer upstream-token"})),
    )
    .await?;
    let staged: Value = http
        .post(format!("{upload_url}?filename=push.txt"))
        .header("Authorization", "Bearer mcp-secret")
        .body("push-me")
        .send()
        .await?
        .json()
        .await?;
    assert!(seen.0.lock().unwrap().is_empty(), "upload pushed early");
    let echo = call_gateway_echo(
        &client,
        "fake",
        json!({"file": {"$gateway_upload": staged["id"]}}),
    )
    .await?;
    assert_eq!(echo["file"], "up-42");
    let seen = seen.0.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let (uri, auth, ctype, body) = &seen[0];
    assert!(uri.contains("/upload?") && uri.contains("tenant=a") && uri.contains("filename=push.txt"));
    assert_eq!(auth, "Bearer upstream-token");
    assert_eq!(ctype, "application/octet-stream");
    assert_eq!(body, b"push-me");

    let _ = client.cancel().await;
    upload_handle.abort();
    let _ = child.kill().await;
    let _ = child.wait().await;
    upstream_ct.cancel();
    let _ = upstream_handle.await;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
