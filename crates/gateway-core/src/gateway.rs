//! The three MCP tools exposed by the gateway and their rmcp ServerHandler.

use std::sync::Arc;

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
    Implementation, JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    ServerConfig, TextContent, Tool, ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{RoleServer, ServerHandler};
use serde::Serialize;
use serde_json::{json, Value};

use crate::registry::{Registry, UpstreamState};

/// Cap a single upstream result so one runaway page cannot eat the model context.
pub const RESULT_BUDGET: usize = 256 << 10;

#[derive(Clone)]
pub struct Gateway {
    registry: Arc<Registry>,
    uploads: Option<Arc<crate::upload::UploadResolver>>,
}

impl Gateway {
    pub fn new(registry: Arc<Registry>) -> Self {
        Self {
            registry,
            uploads: None,
        }
    }

    pub fn with_uploads(mut self, uploads: Arc<crate::upload::UploadResolver>) -> Self {
        self.uploads = Some(uploads);
        self
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    pub fn instructions(&self) -> String {
        format!(
            "Upstream MCP servers behind one endpoint.\n\
             - list_servers: state, tool count, latency and last error of every upstream.\n\
             - list_tools(server, q?, full?): compact index; full=true returns the JSON Schema needed to call a tool.\n\
             - call_tool(server, tool, arguments): arguments pass through unchanged.\n\
             Servers: {}.\n\
             Tool names, ids and text formats belong to the upstream; follow its result text.",
            self.registry.names().join(", ")
        )
    }

    fn unknown_server(&self, server: &str) -> String {
        format!(
            "unknown server {server:?} (configured: {})",
            self.registry.names().join(", ")
        )
    }

    pub async fn list_servers(&self) -> String {
        let mut out = String::from(
            "# server | transport | state | tools | latency_ms | last_error\n",
        );
        for server in self.registry.snapshot() {
            let latency = server
                .latency_ms
                .map(|ms| ms.to_string())
                .unwrap_or_else(|| "-".to_string());
            let error = truncate(server.last_error.as_deref().unwrap_or(""), 160);
            out.push_str(&row(&[
                server.name,
                server.transport,
                state_str(server.state).to_string(),
                server.tools.to_string(),
                latency,
                error,
            ]));
            out.push('\n');
        }
        out
    }

    pub async fn list_tools(
        &self,
        server: &str,
        q: &str,
        full: bool,
    ) -> Result<String, String> {
        if !self.registry.has_server(server) {
            return Err(self.unknown_server(server));
        }
        let tools = self
            .registry
            .tools(server)
            .await
            .map_err(|err| err.to_string())?;
        let mut shown = Vec::new();
        let mut hidden = 0usize;
        for tool in &tools {
            if !self.registry.allowed(server, tool.name.as_ref()) {
                hidden += 1;
                continue;
            }
            let description = tool.description.as_deref().unwrap_or("");
            if !q.is_empty()
                && !contains_fold(&format!("{} {}", tool.name, description), q)
            {
                continue;
            }
            shown.push(tool);
        }
        if shown.is_empty() {
            if !q.is_empty() {
                return Ok(format!("no tools on {server:?} matched {q:?}"));
            }
            return Ok(format!("server {server:?} exposes no tools"));
        }

        let mut out = String::new();
        if full {
            for tool in &shown {
                #[derive(Serialize)]
                struct FullTool<'a> {
                    name: &'a str,
                    #[serde(skip_serializing_if = "Option::is_none")]
                    description: Option<&'a str>,
                    #[serde(rename = "inputSchema", skip_serializing_if = "Option::is_none")]
                    input_schema: Option<&'a JsonObject>,
                }
                let line = serde_json::to_string(&FullTool {
                    name: tool.name.as_ref(),
                    description: tool
                        .description
                        .as_deref()
                        .filter(|d| !d.is_empty()),
                    input_schema: (!tool.input_schema.is_empty()).then_some(tool.input_schema.as_ref()),
                })
                .map_err(|err| format!("encoding schema for {:?}: {err}", tool.name))?;
                out.push_str(&line);
                out.push('\n');
            }
        } else {
            out.push_str("# tool | args | description\n");
            for tool in &shown {
                let description = truncate(tool.description.as_deref().unwrap_or(""), 100);
                out.push_str(&row(&[
                    tool.name.to_string(),
                    arg_summary(tool),
                    description,
                ]));
                out.push('\n');
            }
        }
        out.push_str(&format!(
            "# {} of {} tools on {}",
            shown.len(),
            tools.len(),
            server
        ));
        if hidden > 0 {
            out.push_str(&format!(" ({hidden} hidden by allow/deny)"));
        }
        out.push('\n');
        Ok(bound_text(out))
    }

    async fn list_tools_result(
        &self,
        server: &str,
        q: &str,
        full: bool,
    ) -> CallToolResult {
        match self.list_tools(server, q, full).await {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(msg) => CallToolResult::error(vec![ContentBlock::text(msg)]),
        }
    }

    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, String> {
        if !self.registry.has_server(server) {
            return Err(self.unknown_server(server));
        }
        if tool.is_empty() {
            return Err("tool is required".to_string());
        }
        if !self.registry.allowed(server, tool) {
            return Err(format!(
                "tool {tool:?} is not allowed on server {server:?} by the gateway configuration"
            ));
        }
        let timeout = self.registry.call_timeout();
        let deadline = tokio::time::Instant::now() + timeout;
        let arguments = match (&self.uploads, arguments) {
            (Some(uploads), Some(args)) => match tokio::time::timeout_at(
                deadline,
                uploads.resolve_arguments(server, &args),
            )
            .await
            {
                Ok(result) => Some(result.map_err(|err| format!("upload: {err}"))?),
                Err(_) => return Err("call timeout".to_string()),
            },
            (_, arguments) => arguments,
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err("call timeout".to_string());
        }
        let result = self
            .registry
            .call_tool_with_timeout(server, tool, arguments, remaining)
            .await
            .map_err(|err| err.to_string())?;
        Ok(limit_result(tag_result(result, server, tool)))
    }
}

impl ServerHandler for Gateway {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                "mcp-gateway",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(self.instructions())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(gateway_tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let tool = request.name.as_ref();
        let result = match tool {
            "list_servers" => CallToolResult::success(vec![ContentBlock::text(
                self.list_servers().await,
            )]),
            "list_tools" => {
                let Some(server) = args.get("server").and_then(Value::as_str) else {
                    return Ok(tool_error("server is required"));
                };
                let q = args.get("q").and_then(Value::as_str).unwrap_or("");
                let full = args.get("full").and_then(Value::as_bool).unwrap_or(false);
                return Ok(self.list_tools_result(server, q, full).await.into());
            }
            "call_tool" => {
                let Some(server) = args.get("server").and_then(Value::as_str) else {
                    return Ok(tool_error("server is required"));
                };
                let Some(tool_name) = args.get("tool").and_then(Value::as_str) else {
                    return Ok(tool_error("tool is required"));
                };
                let arguments = match args.get("arguments") {
                    None | Some(Value::Null) => None,
                    Some(Value::Object(map)) => Some(map.clone()),
                    Some(_) => return Ok(tool_error("arguments must be an object")),
                };
                match self.call_tool(server, tool_name, arguments).await {
                    Ok(result) => result,
                    Err(msg) => CallToolResult::error(vec![ContentBlock::text(msg)]),
                }
            }
            other => {
                return Err(ErrorData::invalid_params(
                    format!("unknown tool {other:?}"),
                    None,
                ));
            }
        };
        Ok(result.into())
    }
}

fn tool_error(message: &str) -> CallToolResponse {
    CallToolResult::error(vec![ContentBlock::text(message.to_string())]).into()
}

pub fn gateway_tools() -> Vec<Tool> {
    let mut list_servers = Tool::new(
        "list_servers",
        "List upstream MCP servers with state, tool count, latency and last error.",
        schema(json!({"type": "object", "properties": {}})),
    );
    list_servers.annotations = Some(ToolAnnotations::new().read_only(true));

    let mut list_tools = Tool::new(
        "list_tools",
        "List one upstream's tools: a compact index, or full JSON Schemas with full=true. Use before call_tool.",
        schema(json!({
            "type": "object",
            "properties": {
                "server": {"type": "string", "description": "upstream server name"},
                "q": {"type": "string", "description": "substring filter on tool name or description"},
                "full": {"type": "boolean", "description": "return full JSON Schemas instead of the compact index"}
            },
            "required": ["server"]
        })),
    );
    list_tools.annotations = Some(ToolAnnotations::new().read_only(true));

    let mut call_tool = Tool::new(
        "call_tool",
        "Call a tool on one upstream server. Arguments are passed through unchanged; discover them with list_tools(server, full=true).",
        schema(json!({
            "type": "object",
            "properties": {
                "server": {"type": "string", "description": "upstream server name"},
                "tool": {"type": "string", "description": "tool name from list_tools"},
                "arguments": {"type": "object", "description": "arguments object for that tool; omit when it takes none"}
            },
            "required": ["server", "tool"]
        })),
    );
    call_tool.annotations = Some(ToolAnnotations::new().destructive(true));
    vec![list_servers, list_tools, call_tool]
}

fn schema(value: Value) -> Arc<JsonObject> {
    match value {
        Value::Object(map) => Arc::new(map),
        _ => Arc::new(JsonObject::new()),
    }
}

fn tag_result(mut result: CallToolResult, server: &str, tool: &str) -> CallToolResult {
    if result.is_error == Some(true) && !result.content.is_empty() {
        result.content.insert(
            0,
            ContentBlock::Text(TextContent::new(format!("[{server}/{tool}] "))),
        );
    }
    result
}

fn limit_result(mut result: CallToolResult) -> CallToolResult {
    let mut items = Vec::with_capacity(result.content.len());
    let mut total = 0usize;
    for content in result.content {
        let Ok(encoded) = serde_json::to_vec(&content) else {
            continue;
        };
        total += encoded.len();
        items.push((content, encoded.len()));
    }
    if total <= RESULT_BUDGET {
        result.content = items.into_iter().map(|(c, _)| c).collect();
        return result;
    }
    let mut kept = Vec::new();
    let mut used = 0usize;
    for (content, size) in items {
        if used + size <= RESULT_BUDGET {
            kept.push(content);
            used += size;
            continue;
        }
        if let ContentBlock::Text(text) = content {
            let room = RESULT_BUDGET.saturating_sub(used).saturating_sub(128);
            if room > 0 {
                kept.push(ContentBlock::Text(TextContent::new(cut_utf8(
                    &text.text, room,
                ))));
            }
        }
        break;
    }
    kept.push(ContentBlock::Text(TextContent::new(format!(
        "… (truncated by gateway, {total} bytes total)"
    ))));
    result.content = kept;
    result
}

fn bound_text(text: String) -> String {
    if text.len() <= RESULT_BUDGET {
        return text;
    }
    let result = limit_result(CallToolResult::success(vec![ContentBlock::text(text)]));
    let mut out = String::new();
    for content in result.content {
        if let ContentBlock::Text(text) = content {
            out.push_str(&text.text);
        }
    }
    out
}

fn cut_utf8(s: &str, n: usize) -> String {
    if s.len() <= n {
        return s.to_string();
    }
    let mut end = n;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn arg_summary(tool: &Tool) -> String {
    let Some(properties) = tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
    else {
        return "-".to_string();
    };
    if properties.is_empty() {
        return "-".to_string();
    }
    let required: Vec<&str> = tool
        .input_schema
        .get("required")
        .and_then(Value::as_array)
        .map(|values| values.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut names: Vec<&str> = properties.keys().map(String::as_str).collect();
    names.sort_unstable();
    const MAX: usize = 8;
    let shown = names.len().min(MAX);
    let mut parts = Vec::with_capacity(shown + 1);
    for name in &names[..shown] {
        if required.iter().any(|r| *r == *name) {
            parts.push((*name).to_string());
        } else {
            parts.push(format!("{name}?"));
        }
    }
    if names.len() > shown {
        parts.push(format!("+{}", names.len() - shown));
    }
    parts.join(", ")
}

fn state_str(state: UpstreamState) -> &'static str {
    state.as_str()
}

fn row(cells: &[String]) -> String {
    cells
        .iter()
        .map(|cell| {
            let collapsed = collapse(cell);
            if collapsed.is_empty() {
                "-".to_string()
            } else {
                collapsed
            }
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate(s: &str, n: usize) -> String {
    let s = collapse(s);
    if s.chars().count() <= n {
        s
    } else {
        let mut out: String = s.chars().take(n).collect();
        out.push('…');
        out
    }
}

fn contains_fold(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use rmcp::model::ImageContent;

    use axum::routing::post;
    use axum::Router;
    use axum::Json;
    use std::time::Instant;

    use crate::config::{Config, Upstream, UploadPolicy};
    use crate::registry::{RegistryOptions, Session};
    use crate::upload::{Store, UploadResolver};

    struct FakeState {
        dials: AtomicUsize,
        list_calls: AtomicUsize,
        calls: Mutex<Vec<(String, Option<JsonObject>)>>,
        tools: Vec<Tool>,
        result: Mutex<CallToolResult>,
        call_delay: Duration,
    }

    struct FakeSession {
        state: Arc<FakeState>,
    }

    #[async_trait]
    impl Session for FakeSession {
        async fn list_tools(&self, _max_pages: usize) -> Result<Vec<Tool>, String> {
            self.state.list_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.state.tools.clone())
        }

        async fn call_tool(
            &self,
            name: &str,
            arguments: Option<JsonObject>,
        ) -> Result<CallToolResult, String> {
            if !self.state.call_delay.is_zero() {
                tokio::time::sleep(self.state.call_delay).await;
            }
            self.state
                .calls
                .lock()
                .unwrap()
                .push((name.to_string(), arguments));
            Ok(self.state.result.lock().unwrap().clone())
        }

        async fn close(&self) -> Result<(), String> {
            Ok(())
        }
    }

    fn tool(name: &str, description: &str, raw_schema: Value) -> Tool {
        Tool::new(name.to_string(), description.to_string(), schema(raw_schema))
    }

    fn fixture_tools() -> Vec<Tool> {
        vec![
            tool(
                "search_issues",
                "Find issues. Lots of extra prose that should be truncated from the index.",
                json!({
                    "type": "object",
                    "properties": {
                        "project": {"type": "string"},
                        "limit": {"type": "integer"}
                    },
                    "required": ["project"]
                }),
            ),
            tool("get_issue", "Read one issue.", json!({})),
            tool("create_issue", "Create an issue.", json!({})),
        ]
    }

    fn upstream() -> Upstream {
        Upstream {
            transport: "http".into(),
            url: "http://h/mcp".into(),
            upload: None,
            headers: BTreeMap::new(),
            command: vec![],
            env: BTreeMap::new(),
            cwd: String::new(),
            allow: vec![],
            deny: vec![],
            idle_timeout: None,
            upload_requires_any: None,
        }
    }

    fn setup(result: CallToolResult, up: Upstream) -> (Gateway, Arc<FakeState>) {
        setup_with_tools(result, up, fixture_tools())
    }

    fn setup_with_tools(
        result: CallToolResult,
        up: Upstream,
        tools: Vec<Tool>,
    ) -> (Gateway, Arc<FakeState>) {
        setup_with_options(result, up, tools, Duration::from_secs(1), Duration::ZERO)
    }

    fn setup_with_options(
        result: CallToolResult,
        up: Upstream,
        tools: Vec<Tool>,
        call_timeout: Duration,
        call_delay: Duration,
    ) -> (Gateway, Arc<FakeState>) {
        let state = Arc::new(FakeState {
            dials: AtomicUsize::new(0),
            list_calls: AtomicUsize::new(0),
            calls: Mutex::new(Vec::new()),
            tools,
            result: Mutex::new(result),
            call_delay,
        });
        let state2 = Arc::clone(&state);
        let dialer = Arc::new(move |_name: &str, _cfg: &Upstream| {
            state2.dials.fetch_add(1, Ordering::SeqCst);
            let state2 = Arc::clone(&state2);
            let fut = async move { Ok(Arc::new(FakeSession { state: state2 }) as Arc<dyn Session>) };
            Box::pin(fut) as crate::registry::DialFuture
        });
        let mut cfg: Config = serde_json::from_str(r#"{"servers":{}}"#).unwrap();
        cfg.servers.insert("red".into(), up);
        let mut opts = RegistryOptions::new(dialer);
        opts.connect_timeout = Duration::from_secs(1);
        opts.call_timeout = call_timeout;
        let reg = Arc::new(Registry::new(&cfg, opts));
        (Gateway::new(reg), state)
    }

    fn ok_result() -> CallToolResult {
        CallToolResult::success(vec![ContentBlock::text("ok")])
    }

    #[tokio::test]
    async fn list_tools_compact_full_filter_and_hidden() {
        let mut up = upstream();
        up.deny = vec!["create_issue".into()];
        let (gw, _) = setup(ok_result(), up);
        let text = gw.list_tools("red", "", false).await.unwrap();
        assert!(text.contains("# tool | args | description"));
        assert!(text.contains("search_issues | limit?, project |"));
        assert!(text.contains("# 2 of 3 tools on red (1 hidden by allow/deny)"));
        assert!(!text.contains("create_issue |"));

        let full = gw.list_tools("red", "search", true).await.unwrap();
        assert!(full.contains("\"inputSchema\""));
        assert!(full.contains("search_issues"));
        assert!(!full.contains("get_issue"));

        let err = gw.list_tools("missing", "", false).await.unwrap_err();
        assert!(err.contains("unknown server \"missing\""));
    }

    #[tokio::test]
    async fn call_passes_arguments_and_tags_errors() {
        let (gw, state) = setup(
            CallToolResult::error(vec![ContentBlock::text("upstream failed")]),
            upstream(),
        );
        let mut args = JsonObject::new();
        args.insert("id".into(), json!(9007199254740993i64));
        args.insert("name".into(), json!("中文"));
        let result = gw.call_tool("red", "get_issue", Some(args.clone())).await.unwrap();
        assert_eq!(result.is_error, Some(true));
        let first = result.content[0].as_text().unwrap();
        assert_eq!(first.text, "[red/get_issue] ");
        let recorded = state.calls.lock().unwrap().clone();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, "get_issue");
        assert_eq!(recorded[0].1.as_ref(), Some(&args));
    }

    #[tokio::test]
    async fn passthrough_images_and_error_prefix() {
        let (gw, _) = setup(
            CallToolResult::success(vec![
                ContentBlock::text("hello"),
                ContentBlock::Image(ImageContent::new("aGVsbG8=", "image/png")),
            ]),
            upstream(),
        );
        let result = gw.call_tool("red", "get_issue", None).await.unwrap();
        assert_eq!(result.content.len(), 2);
        assert!(matches!(result.content[1], ContentBlock::Image(_)));
        assert_eq!(result.is_error, Some(false));
    }

    #[tokio::test]
    async fn deny_blocks_before_connecting() {
        let mut up = upstream();
        up.deny = vec!["danger".into()];
        let (gw, state) = setup(ok_result(), up);
        let err = gw.call_tool("red", "danger", None).await.unwrap_err();
        assert!(err.contains("not allowed"));
        assert_eq!(state.dials.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn truncates_large_text_on_utf8_boundary() {
        let big = "字".repeat(100_000);
        let (gw, _) = setup(
            CallToolResult::success(vec![ContentBlock::text(big.clone())]),
            upstream(),
        );
        let result = gw.call_tool("red", "get_issue", None).await.unwrap();
        assert_eq!(result.content.len(), 2);
        let marker = result.content[1].as_text().unwrap();
        assert!(marker.text.contains("truncated by gateway"));
        let first = result.content[0].as_text().unwrap();
        assert!(first.text.len() <= RESULT_BUDGET);
        assert!(first.text.is_char_boundary(first.text.len()));
        // No broken UTF-8 char at the cut.
        assert_eq!(first.text.chars().count() * 3, first.text.len());
    }

    #[tokio::test]
    async fn full_list_tools_is_truncated_to_result_budget() {
        let description = "x".repeat(2000);
        let tools: Vec<Tool> = (0..300)
            .map(|i| tool(&format!("tool_{i}"), &description, json!({})))
            .collect();
        let (gw, _) = setup_with_tools(ok_result(), upstream(), tools);
        let direct = gw.list_tools("red", "", true).await.unwrap();
        assert!(direct.len() <= RESULT_BUDGET);
        assert!(direct.contains("truncated by gateway"));
        let result = gw.list_tools_result("red", "", true).await;
        assert_eq!(result.is_error, Some(false));
        assert_eq!(result.content.len(), 1);
        let text = result.content[0].as_text().expect("text");
        assert!(text.text.len() <= RESULT_BUDGET);
        assert!(text.text.contains("truncated by gateway"));
    }

    #[tokio::test]
    async fn call_timeout_is_shared_by_upload_and_upstream_phases() {
        async fn slow_upload() -> Json<Value> {
            tokio::time::sleep(Duration::from_millis(300)).await;
            Json(json!({"id": "up-1"}))
        }
        let app = Router::new().route("/upload", post(slow_upload));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut up = upstream();
        up.upload = Some(UploadPolicy {
            mode: "http_upload".into(),
            url: format!("http://{addr}/upload"),
        });
        let (gw, _) = setup_with_options(
            ok_result(),
            up,
            fixture_tools(),
            Duration::from_millis(400),
            Duration::from_millis(300),
        );
        let dir = std::env::temp_dir().join(format!(
            "mcp-gateway-gateway-timeout-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Arc::new(Store::new(&dir, Duration::from_secs(60)));
        let staged = store
            .save_body("a.txt", axum::body::Body::from("data"), 100)
            .await
            .unwrap();
        let resolver = Arc::new(
            UploadResolver::new(Arc::clone(&store), Arc::clone(gw.registry())).unwrap(),
        );
        let gw = gw.with_uploads(resolver);
        let mut args = JsonObject::new();
        args.insert(
            "file".into(),
            json!({"$gateway_upload": staged.id}),
        );
        let started = Instant::now();
        let err = gw.call_tool("red", "get_issue", Some(args)).await.unwrap_err();
        assert!(err.to_lowercase().contains("timeout"), "err: {err}");
        assert!(started.elapsed() < Duration::from_millis(700));
        handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn list_servers_reflects_state() {
        let (gw, _) = setup(ok_result(), upstream());
        let initial = gw.list_servers().await;
        assert!(initial.contains("red | http | unknown | 0"));
        gw.call_tool("red", "get_issue", None).await.unwrap();
        let after = gw.list_servers().await;
        assert!(after.contains("red | http | up |"));
    }

    #[test]
    fn catalog_budget() {
        let listed = ListToolsResult::with_all_items(gateway_tools());
        let bytes = serde_json::to_vec(&listed).unwrap();
        assert!(
            bytes.len() <= 1536,
            "tools/list is {} bytes, budget is 1536",
            bytes.len()
        );
    }

    #[test]
    fn server_info_lists_upstreams() {
        let (gw, _) = setup(ok_result(), upstream());
        let info = gw.get_info();
        assert!(info.capabilities.tools.is_some());
        assert!(info
            .instructions
            .as_deref()
            .unwrap_or("")
            .contains("Servers: red"));
    }
}
