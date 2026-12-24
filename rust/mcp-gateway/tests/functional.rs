use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::http::{HeaderName, HeaderValue};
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

async fn start_fake_upstream() -> Result<(String, CancellationToken, tokio::task::JoinHandle<()>), Box<dyn std::error::Error>> {
    let ct = CancellationToken::new();
    let service: StreamableHttpService<FakeUpstream, LocalSessionManager> =
        StreamableHttpService::new(
            || Ok(FakeUpstream),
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

#[tokio::test]
async fn http_and_stdio_gateway_serve_mcp_with_auth() -> Result<(), Box<dyn std::error::Error>> {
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

#[tokio::test]
async fn management_api_hot_reload_and_sse() -> Result<(), Box<dyn std::error::Error>> {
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
