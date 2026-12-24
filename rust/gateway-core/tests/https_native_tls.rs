#![cfg(target_os = "linux")]
//! Verifies an upstream MCP server over HTTPS through rmcp's native-tls
//! (system OpenSSL on Linux). The self-signed certificate is trusted only in
//! this test process via SSL_CERT_FILE.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use openssl::asn1::Asn1Time;
use openssl::hash::MessageDigest;
use openssl::pkey::{PKey, Private};
use openssl::rsa::Rsa;
use openssl::ssl::{SslAcceptor, SslMethod, SslStream};
use openssl::x509::extension::{BasicConstraints, KeyUsage, SubjectAlternativeName};
use openssl::x509::{X509NameBuilder, X509};
use serde_json::{json, Value};

use gateway_core::config::Upstream;
use gateway_core::session;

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

fn make_cert() -> Result<(X509, PKey<Private>), Box<dyn std::error::Error>> {
    let key = PKey::from_rsa(Rsa::generate(2048)?)?;
    let mut name = X509NameBuilder::new()?;
    name.append_entry_by_text("CN", "localhost")?;
    let name = name.build();
    let mut builder = X509::builder()?;
    builder.set_version(2)?;
    builder.set_subject_name(&name)?;
    builder.set_issuer_name(&name)?;
    builder.set_pubkey(&key)?;
    let not_before = Asn1Time::days_from_now(0)?;
    let not_after = Asn1Time::days_from_now(1)?;
    builder.set_not_before(&not_before)?;
    builder.set_not_after(&not_after)?;
    let san = SubjectAlternativeName::new()
        .dns("localhost")
        .ip("127.0.0.1")
        .build(&builder.x509v3_context(None, None))?;
    builder.append_extension(san)?;
    builder.append_extension(BasicConstraints::new().critical().ca().build()?)?;
    builder.append_extension(
        KeyUsage::new()
            .critical()
            .digital_signature()
            .key_encipherment()
            .key_cert_sign()
            .build()?,
    )?;
    builder.sign(&key, MessageDigest::sha256())?;
    Ok((builder.build(), key))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn read_request(stream: &mut SslStream<TcpStream>) -> Option<(String, Vec<u8>)> {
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

fn respond(stream: &mut SslStream<TcpStream>, status: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
    let _ = stream.flush();
}

fn handle_request(stream: &mut SslStream<TcpStream>) {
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
    let (cert, key) = make_cert()?;
    let cert_file = std::env::temp_dir().join(format!(
        "mcp-gateway-https-test-{}.pem",
        std::process::id()
    ));
    std::fs::write(&cert_file, cert.to_pem()?)?;
    std::env::set_var("SSL_CERT_FILE", &cert_file);
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");

    let mut acceptor = SslAcceptor::mozilla_intermediate(SslMethod::tls())?;
    acceptor.set_private_key(&key)?;
    acceptor.set_certificate(&cert)?;
    acceptor.check_private_key()?;
    let acceptor = Arc::new(acceptor.build());

    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        while !stop_thread.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let acceptor = Arc::clone(&acceptor);
                    thread::spawn(move || {
                        if let Ok(mut tls) = acceptor.accept(stream) {
                            handle_request(&mut tls);
                        }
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
async fn https_upstream_works_with_native_tls() -> Result<(), Box<dyn std::error::Error>> {
    let server = start_server()?;
    let upstream = Upstream {
        transport: "http".into(),
        url: format!("https://localhost:{}/mcp", server.addr.port()),
        upload_url: String::new(),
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
    let tools = session.list_tools().await.map_err(std::io::Error::other)?;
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
