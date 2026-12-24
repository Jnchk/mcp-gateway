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
