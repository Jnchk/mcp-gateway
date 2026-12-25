//! rmcp-backed upstream sessions and the default dialer.

use std::collections::{HashMap, HashSet};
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
    async fn list_tools(&self, max_pages: usize) -> Result<Vec<Tool>, String> {
        let max_pages = max_pages.max(1);
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen_cursors = HashSet::new();
        for _ in 0..max_pages {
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
                Some(next) if !next.is_empty() => {
                    if !seen_cursors.insert(next.clone()) {
                        return Err(format!(
                            "upstream returned a repeated tool-list cursor {next:?}"
                        ));
                    }
                    cursor = Some(next);
                }
                _ => return Ok(tools),
            }
        }
        Err(format!(
            "upstream tool list exceeded max_tool_pages={max_pages}; raise max_tool_pages if the upstream really has this many pages"
        ))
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
                    let mut line = Vec::new();
                    let mut truncated = false;
                    loop {
                        match read_capped_stderr_line(&mut reader, &mut line, &mut truncated).await {
                            Ok(true) => {
                                eprintln!("{}", format_stderr_line(&prefix, &line, truncated));
                            }
                            Ok(false) | Err(_) => break,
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

const MAX_STDERR_LINE: usize = 4096;

fn append_capped_line(line: &mut Vec<u8>, chunk: &[u8], truncated: &mut bool) {
    if *truncated {
        return;
    }
    let room = MAX_STDERR_LINE.saturating_sub(line.len());
    if chunk.len() > room {
        line.extend_from_slice(&chunk[..room]);
        *truncated = true;
    } else {
        line.extend_from_slice(chunk);
    }
}

async fn read_capped_stderr_line<R>(
    reader: &mut R,
    line: &mut Vec<u8>,
    truncated: &mut bool,
) -> std::io::Result<bool>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    line.clear();
    *truncated = false;
    loop {
        let (consume, done) = {
            let buf = reader.fill_buf().await?;
            if buf.is_empty() {
                return Ok(!line.is_empty());
            }
            if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                append_capped_line(line, &buf[..=pos], truncated);
                (pos + 1, true)
            } else {
                append_capped_line(line, buf, truncated);
                (buf.len(), false)
            }
        };
        reader.consume(consume);
        if done {
            return Ok(true);
        }
    }
}

fn format_stderr_line(name: &str, bytes: &[u8], truncated: bool) -> String {
    let mut line = String::from_utf8_lossy(bytes)
        .trim_end_matches(['\r', '\n'])
        .to_string();
    if truncated {
        line.push_str("… (truncated)");
    }
    prefixed_stderr_line(name, &line)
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
            format_stderr_line("tokensave", b"bad \xff byte\r\n", false),
            "[tokensave] bad \u{fffd} byte"
        );
    }

    #[tokio::test]
    async fn read_capped_stderr_line_limits_long_lines() {
        use tokio::io::{AsyncWriteExt, BufReader};

        let (mut writer, stream) = tokio::io::duplex(64);
        let long_len = MAX_STDERR_LINE + 512;
        let writer_task = tokio::spawn(async move {
            writer.write_all(&vec![b'a'; long_len]).await.unwrap();
            writer.write_all(b"\nok\r\n").await.unwrap();
        });
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        let mut truncated = false;

        assert!(read_capped_stderr_line(&mut reader, &mut line, &mut truncated)
            .await
            .unwrap());
        assert_eq!(line.len(), MAX_STDERR_LINE);
        assert!(truncated);
        let formatted = format_stderr_line("up", &line, truncated);
        assert_eq!(
            formatted,
            format!("[up] {}… (truncated)", "a".repeat(MAX_STDERR_LINE))
        );

        assert!(read_capped_stderr_line(&mut reader, &mut line, &mut truncated)
            .await
            .unwrap());
        assert!(!truncated);
        assert_eq!(format_stderr_line("up", &line, truncated), "[up] ok");
        assert!(!read_capped_stderr_line(&mut reader, &mut line, &mut truncated)
            .await
            .unwrap());
        writer_task.await.unwrap();
    }
}
