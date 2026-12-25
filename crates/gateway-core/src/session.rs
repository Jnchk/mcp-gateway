//! rmcp-backed upstream sessions and the default dialer.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::Arc;

use async_trait::async_trait;
use http::{HeaderName, HeaderValue};
use tokio::io::AsyncBufReadExt;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, Implementation,
    JsonObject, PaginatedRequestParams, Tool,
};
use rmcp::service::{Peer, RunningService};
use rmcp::transport::{
    IntoTransport, StreamableHttpClientTransport, TokioChildProcess,
};
use rmcp::{RoleClient, ServiceExt};

use crate::config::Upstream;
use crate::registry::{DialFuture, Dialer, Session};

struct RmcpSession {
    peer: Peer<RoleClient>,
    service: tokio::sync::Mutex<RunningService<RoleClient, ClientConfig>>,
}

#[async_trait]
impl Session for RmcpSession {
    async fn list_tools(&self) -> Result<Vec<Tool>, String> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let params = cursor
                .as_ref()
                .map(|c| PaginatedRequestParams::default().with_cursor(Some(c.clone())));
            let page = self
                .peer
                .list_tools(params)
                .await
                .map_err(|e| e.to_string())?;
            tools.extend(page.tools);
            match page.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => return Ok(tools),
            }
        }
        Ok(tools)
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, String> {
        let mut params = CallToolRequestParams::new(name.to_string());
        if let Some(arguments) = arguments {
            params = params.with_arguments(arguments);
        }
        self.peer.call_tool(params).await.map_err(|e| e.to_string())
    }

    async fn close(&self) -> Result<(), String> {
        let mut service = self.service.lock().await;
        service.close().await.map(|_| ()).map_err(|e| e.to_string())
    }
}

fn client_config() -> ClientConfig {
    ClientConfig::new(
        ClientCapabilities::default(),
        Implementation::new("mcp-gateway", env!("CARGO_PKG_VERSION")),
    )
}

async fn finish_connect<T, E, A>(transport: T) -> Result<Arc<dyn Session>, String>
where
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let service = client_config()
        .serve(transport)
        .await
        .map_err(|e| e.to_string())?;
    let peer = service.peer().clone();
    let session = RmcpSession {
        peer,
        service: tokio::sync::Mutex::new(service),
    };
    Ok(Arc::new(session))
}

/// Connect to one upstream over its configured transport.
pub async fn connect(upstream: &Upstream) -> Result<Arc<dyn Session>, String> {
    connect_named("upstream", upstream).await
}

/// Connect to one named upstream; stdio stderr lines are prefixed with `[name]`.
pub async fn connect_named(name: &str, upstream: &Upstream) -> Result<Arc<dyn Session>, String> {
    crate::install_crypto_provider();
    match upstream.transport.as_str() {
        "http" => {
            let mut headers = HashMap::new();
            for (name, value) in &upstream.headers {
                let key = HeaderName::from_bytes(name.as_bytes())
                    .map_err(|e| format!("invalid header name {name:?}: {e}"))?;
                let value = HeaderValue::from_str(value)
                    .map_err(|e| format!("invalid header value for {name:?}: {e}"))?;
                headers.insert(key, value);
            }
            let config = rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
                upstream.url.clone(),
            )
            .custom_headers(headers);
            let transport = StreamableHttpClientTransport::from_config(config);
            finish_connect(transport).await
        }
        "stdio" => {
            let Some(program) = upstream.command.first() else {
                return Err("stdio upstream requires a command".to_string());
            };
            let mut cmd = tokio::process::Command::new(program);
            cmd.args(&upstream.command[1..]);
            if !upstream.cwd.is_empty() {
                cmd.current_dir(&upstream.cwd);
            }
            for (key, value) in &upstream.env {
                cmd.env(key, value);
            }
            let (transport, stderr) = TokioChildProcess::builder(cmd)
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("spawn {program:?}: {e}"))?;
            if let Some(stderr) = stderr {
                let prefix = name.to_string();
                tokio::spawn(async move {
                    let mut reader = tokio::io::BufReader::new(stderr);
                    let mut buf = Vec::new();
                    loop {
                        buf.clear();
                        match reader.read_until(b'\n', &mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                eprintln!("{}", format_stderr_bytes(&prefix, &buf));
                            }
                        }
                    }
                });
            }
            finish_connect(transport).await
        }
        other => Err(format!("unsupported transport {other:?}")),
    }
}

/// Default dialer used by the Rust gateway binary.
pub fn dialer() -> Dialer {
    Arc::new(|name: &str, upstream: &Upstream| -> DialFuture {
        let name = name.to_string();
        let upstream = upstream.clone();
        Box::pin(async move {
            connect_named(&name, &upstream)
                .await
                .map_err(|err| format!("{name}: {err}"))
        })
    })
}

fn prefixed_stderr_line(name: &str, line: &str) -> String {
    format!("[{name}] {line}")
}

fn format_stderr_bytes(name: &str, bytes: &[u8]) -> String {
    let line = String::from_utf8_lossy(bytes);
    prefixed_stderr_line(name, line.trim_end_matches(['\r', '\n']))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_upstream_stderr_lines() {
        assert_eq!(
            prefixed_stderr_line("tokensave", "listening on stdio"),
            "[tokensave] listening on stdio"
        );
    }

    #[test]
    fn decodes_non_utf8_stderr_lines_lossily() {
        assert_eq!(
            format_stderr_bytes("tokensave", b"bad \xff byte\r\n"),
            "[tokensave] bad \u{fffd} byte"
        );
    }
}
