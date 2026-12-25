#![cfg(target_os = "linux")]
//! Verifies an upstream MCP server over HTTPS through rmcp's rustls transport
//! (ring crypto provider). The test TLS server also runs on rustls, using a
//! self-signed certificate trusted only in this test process via SSL_CERT_FILE.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use base64::Engine;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::{json, Value};

use gateway_core::config::Upstream;
use gateway_core::session;

const CA_B64: &str = "MIIBoDCCAUegAwIBAgIUZzjXOfA41r5kAgm7uQt//k1efhIwCgYIKoZIzj0EAwIwHjEcMBoGA1UEAwwTbWNwLWdhdGV3YXkgdGVzdCBDQTAeFw0yNjEyMjQxNjAwMjFaFw0zNjEyMjExNjAwMjFaMB4xHDAaBgNVBAMME21jcC1nYXRld2F5IHRlc3QgQ0EwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAAR7z2aaaZWbJ++ctC9w44Y+QItTivXVqCF4xTqYgVMNCbvMmNYtD18Ge+eqIvNsNRhctxvx+kXpE59PnMIYhL5Eo2MwYTAdBgNVHQ4EFgQUBt+ZJ2la/oOLrYvk+13Ip3wvZtIwHwYDVR0jBBgwFoAUBt+ZJ2la/oOLrYvk+13Ip3wvZtIwDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwCgYIKoZIzj0EAwIDRwAwRAIgacl3P2Oel2AnyIF1lkH6khVcCtKTdfyI9bCJUr2zJrMCIEQsiw+S07Ze4XGUeyfJQWWdj+dftO0xHm9Vlh+Kfucf";
const CERT_B64: &str = "MIIBwTCCAWegAwIBAgIUWaL0h2l2d/JXPIIIG2zYK0MT2NAwCgYIKoZIzj0EAwIwHjEcMBoGA1UEAwwTbWNwLWdhdGV3YXkgdGVzdCBDQTAeFw0yNjEyMjQxNjAwMjFaFw0zNjEyMjExNjAwMjFaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABPXyrEOPnviIVQRuNJbeRMuVPLuPrbNoiNCuC99oVfFSjCPk6FnZRYuVXQqqRfryq59pyJapqmyjHJeA+HANU5OjgYwwgYkwCQYDVR0TBAIwADALBgNVHQ8EBAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwEwGgYDVR0RBBMwEYIJbG9jYWxob3N0hwR/AAABMB0GA1UdDgQWBBQDqlApve3KyfeNvIvsz9A9/Eij8DAfBgNVHSMEGDAWgBQG35knaVr+g4uti+T7XcinfC9m0jAKBggqhkjOPQQDAgNIADBFAiEAxiM+S2nKi/g2BEc65IdBAkNjlvN5uqE1SAlRyc3T65ACIAhlsTcem6oxWx+6Ilqvv0OiUoW4B9txXHc9Zj/k79Pf";
const KEY_B64: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgmy3Oryl2IoW2/QjFLSWa+kdMc9Huu3W8zn1DColpRMihRANCAAT18qxDj574iFUEbjSW3kTLlTy7j62zaIjQrgvfaFXxUowj5OhZ2UWLlV0KqkX68qufaciWqapsoxyXgPhwDVOT";

struct TestServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
    cert_file: PathBuf,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.cert_file);
    }
}

fn decode(input: &str) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    Ok(base64::engine::general_purpose::STANDARD.decode(input)?)
}

fn pem(label: &str, der: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(der);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in encoded.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(chunk).expect("base64 is ASCII"));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn read_request<R: Read>(stream: &mut R) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            break pos;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let method = head.lines().next()?.split_whitespace().next()?.to_string();
    let content_length = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buf.len() < body_start + content_length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Some((
        method,
        buf[body_start..body_start + content_length].to_vec(),
    ))
}

fn respond<W: Write>(stream: &mut W, status: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn handle_request<S: Read + Write>(stream: &mut S) {
    let Some((method, body)) = read_request(stream) else {
        return;
    };
    if method != "POST" {
        respond(stream, "405 Method Not Allowed", b"");
        return;
    }
    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        respond(stream, "400 Bad Request", b"");
        return;
    };
    let Some(id) = request.get("id").cloned() else {
        // Notification (notifications/initialized, ...).
        respond(stream, "202 Accepted", b"");
        return;
    };
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let result = match method {
        "initialize" => json!({
            "protocolVersion": request
                .pointer("/params/protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("2025-06-18"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "https-test", "version": "0.1"}
        }),
        "tools/list" => json!({
            "tools": [{
                "name": "echo",
                "description": "Echo text",
                "inputSchema": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"]
                }
            }]
        }),
        "tools/call" => json!({
            "content": [{"type": "text", "text": "tls ok"}],
            "isError": false
        }),
        "ping" => json!({}),
        other => {
            let error = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": format!("method not found: {other}")}
            });
            respond(
                stream,
                "200 OK",
                serde_json::to_string(&error).unwrap_or_default().as_bytes(),
            );
            return;
        }
    };
    let response = json!({"jsonrpc": "2.0", "id": id, "result": result});
    respond(
        stream,
        "200 OK",
        serde_json::to_string(&response).unwrap_or_default().as_bytes(),
    );
}

fn start_server() -> Result<TestServer, Box<dyn std::error::Error>> {
    let ca_der = decode(CA_B64)?;
    let cert_der = decode(CERT_B64)?;
    let key_der = decode(KEY_B64)?;
    let cert_file = std::env::temp_dir().join(format!(
        "mcp-gateway-https-test-{}.pem",
        std::process::id()
    ));
    std::fs::write(&cert_file, pem("CERTIFICATE", &ca_der))?;
    std::env::set_var("SSL_CERT_FILE", &cert_file);
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert_der)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
        )?;
    let config = Arc::new(config);

    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_thread.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let config = Arc::clone(&config);
                    thread::spawn(move || {
                        let Ok(conn) = ServerConnection::new(config) else {
                            return;
                        };
                        let mut tls = StreamOwned::new(conn, stream);
                        handle_request(&mut tls);
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    Ok(TestServer {
        addr,
        stop,
        handle: Some(handle),
        cert_file,
    })
}

#[tokio::test]
async fn https_upstream_works_with_rustls() -> Result<(), Box<dyn std::error::Error>> {
    gateway_core::install_crypto_provider();
    let server = start_server()?;
    let upstream = Upstream {
        transport: "http".into(),
        url: format!("https://localhost:{}/mcp", server.addr.port()),
        upload: None,
        headers: BTreeMap::new(),
        command: vec![],
        env: BTreeMap::new(),
        cwd: String::new(),
        allow: vec![],
        deny: vec![],
        idle_timeout: None,
        upload_requires_any: None,
    };
    let session = session::connect(&upstream)
        .await
        .map_err(std::io::Error::other)?;
    let tools = session.list_tools(100).await.map_err(std::io::Error::other)?;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name.as_ref(), "echo");

    let mut args = serde_json::Map::new();
    args.insert("text".into(), json!("hi"));
    let result = session
        .call_tool("echo", Some(args))
        .await
        .map_err(std::io::Error::other)?;
    assert_eq!(result.is_error, Some(false));
    let text = result.content[0].as_text().expect("text content");
    assert_eq!(text.text, "tls ok");
    session.close().await.map_err(std::io::Error::other)?;
    drop(server);
    Ok(())
}
