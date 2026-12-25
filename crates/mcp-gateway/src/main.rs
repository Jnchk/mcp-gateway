//! Rust mcp-gateway: MCP server over stdio or Streamable HTTP.
//! Runs the separate management API/hot-reload listener alongside it.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Extension, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use gateway_core::config::Config;
use gateway_core::mgmt::{self, ConfigManager, ManagerOptions};
use gateway_core::upload;
use gateway_core::{config, gateway::Gateway, registry, session};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService,
};
use rmcp::ServiceExt;
use tokio_util::sync::CancellationToken;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug)]
struct Cli {
    config: Option<PathBuf>,
    stdio: bool,
    version: bool,
    help: bool,
}

fn parse_args<I: Iterator<Item = String>>(mut args: I) -> Result<Cli, String> {
    let mut cli = Cli {
        config: None,
        stdio: false,
        version: false,
        help: false,
    };
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => cli.version = true,
            "--help" | "-h" => cli.help = true,
            "--stdio" => cli.stdio = true,
            "--config" | "-c" => {
                let Some(value) = args.next() else {
                    return Err("--config requires a path".to_string());
                };
                cli.config = Some(PathBuf::from(value));
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(cli)
}

fn authorized_header(header_value: Option<&str>, token: &str) -> bool {
    if token.is_empty() {
        return true;
    }
    let got = header_value
        .unwrap_or("")
        .strip_prefix("Bearer ")
        .unwrap_or(header_value.unwrap_or(""));
    let a = got.as_bytes();
    let b = token.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn require_mcp_token(
    State(token): State<String>,
    req: Request,
    next: Next,
) -> Response {
    let header = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if !authorized_header(header, &token) {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .body(axum::body::Body::from("unauthorized\n"))
            .unwrap_or_else(|_| Response::new(axum::body::Body::empty()));
    }
    next.run(req).await
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn spawn_signal_task(ct: CancellationToken) {
    tokio::spawn(async move {
        wait_for_shutdown().await;
        ct.cancel();
    });
}

fn build_registry(cfg: &Config) -> Arc<registry::Registry> {
    Arc::new(registry::Registry::new(
        cfg,
        registry::RegistryOptions::from_config(cfg, session::dialer()),
    ))
}

fn spawn_router_tasks(
    tasks: &mut tokio::task::JoinSet<Result<(), String>>,
    listeners: Vec<tokio::net::TcpListener>,
    router: Router,
    prefix: impl Into<String>,
    ct: CancellationToken,
) {
    let prefix = prefix.into();
    for listener in listeners {
        let router = router.clone();
        let ct = ct.clone();
        let prefix = prefix.clone();
        tasks.spawn(async move {
            if let Ok(addr) = listener.local_addr() {
                eprintln!("{prefix} {addr}");
            }
            axum::serve(listener, router)
                .with_graceful_shutdown(async move { ct.cancelled_owned().await })
                .await
                .map_err(|err| format!("server: {err}"))
        });
    }
}

async fn drain_tasks(tasks: &mut tokio::task::JoinSet<Result<(), String>>) {
    let drain = async { while tasks.join_next().await.is_some() {} };
    if tokio::time::timeout(Duration::from_secs(5), drain).await.is_err() {
        tasks.abort_all();
    }
}

async fn run_stdio(
    cfg: &Config,
    manager: Arc<ConfigManager>,
    reg: Arc<registry::Registry>,
    uploads: Arc<upload::UploadResolver>,
    ct: CancellationToken,
) -> Result<(), String> {
    let mgmt_addrs = cfg.management_addrs();
    let mgmt_listeners = if mgmt_addrs.is_empty() {
        Vec::new()
    } else {
        bind_listeners(&mgmt_addrs).await?
    };
    let mut tasks = tokio::task::JoinSet::new();
    if !mgmt_listeners.is_empty() {
        let router = mgmt::router(Arc::clone(&manager), cfg.management.token.clone());
        spawn_router_tasks(&mut tasks, mgmt_listeners, router, "management listening", ct.clone());
    }
    let reg2 = Arc::clone(&reg);
    let ct2 = ct.clone();
    let stdio_fut = async move {
        let gateway = Gateway::new(Arc::clone(&reg2)).with_uploads(uploads);
        let running = gateway
            .serve_with_ct(rmcp::transport::stdio(), ct2.child_token())
            .await
            .map_err(|e| format!("stdio initialize: {e}"))?;
        let _ = running.waiting().await;
        Ok::<(), String>(())
    };
    let result = if tasks.is_empty() {
        stdio_fut.await
    } else {
        tokio::select! {
            res = stdio_fut => res,
            joined = tasks.join_next() => {
                let err = match joined {
                    Some(Ok(Err(err))) => Some(err),
                    Some(Err(err)) => Some(format!("management task: {err}")),
                    _ => None,
                };
                ct.cancel();
                match err {
                    Some(err) => Err(err),
                    None => Ok(()),
                }
            }
        }
    };
    ct.cancel();
    drain_tasks(&mut tasks).await;
    result
}

async fn bind_listeners(addrs: &[String]) -> Result<Vec<tokio::net::TcpListener>, String> {
    let mut listeners = Vec::with_capacity(addrs.len());
    for addr in addrs {
        match tokio::net::TcpListener::bind(addr).await {
            Ok(ln) => listeners.push(ln),
            Err(err) => {
                return Err(format!("listen {addr}: {err}"));
            }
        }
    }
    Ok(listeners)
}

async fn run_http(
    cfg: &Config,
    manager: Arc<ConfigManager>,
    reg: Arc<registry::Registry>,
    store: Arc<upload::Store>,
    uploads: Arc<upload::UploadResolver>,
    ct: CancellationToken,
) -> Result<(), String> {
    let gateway = Gateway::new(Arc::clone(&reg)).with_uploads(uploads);
    let session_manager: Arc<LocalSessionManager> = Arc::new(LocalSessionManager::default());
    let service: StreamableHttpService<Gateway, LocalSessionManager> =
        StreamableHttpService::new(
            move || Ok(gateway.clone()),
            session_manager,
            StreamableHttpServerConfig::default()
                .with_json_response(true)
                .with_cancellation_token(ct.child_token()),
        );

    let path: &'static str = Box::leak(cfg.path.clone().into_boxed_str());
    let upload_state = Arc::new(upload::UploadHttpState {
        store: Arc::clone(&store),
        registry: Arc::clone(&reg),
        max_upload: u64::try_from(cfg.max_upload).unwrap_or(0),
    });
    let router = Router::new()
        .route_service(path, service)
        .route("/upload/{server}", post(upload::upload_handler))
        .layer(Extension(upload_state));
    let router = if cfg.token.is_empty() {
        router
    } else {
        router.layer(middleware::from_fn_with_state(
            cfg.token.clone(),
            require_mcp_token,
        ))
    };

    let business_listeners = bind_listeners(&cfg.listen_addrs()).await?;
    let mgmt_addrs = cfg.management_addrs();
    let mgmt_listeners = if mgmt_addrs.is_empty() {
        Vec::new()
    } else {
        bind_listeners(&mgmt_addrs).await?
    };
    let mut tasks = tokio::task::JoinSet::new();
    spawn_router_tasks(
        &mut tasks,
        business_listeners,
        router,
        &format!("listening path={}", cfg.path),
        ct.clone(),
    );
    if !mgmt_listeners.is_empty() {
        let mgmt_router = mgmt::router(Arc::clone(&manager), cfg.management.token.clone());
        spawn_router_tasks(
            &mut tasks,
            mgmt_listeners,
            mgmt_router,
            "management listening",
            ct.clone(),
        );
    }

    let mut first_error: Option<String> = None;
    loop {
        tokio::select! {
            _ = ct.cancelled() => break,
            joined = tasks.join_next() => {
                match joined {
                    Some(Ok(Ok(()))) => break,
                    Some(Ok(Err(err))) => {
                        first_error = Some(err);
                        break;
                    }
                    Some(Err(err)) => {
                        first_error = Some(format!("server task: {err}"));
                        break;
                    }
                    None => break,
                }
            }
        }
    }
    ct.cancel();
    drain_tasks(&mut tasks).await;
    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    gateway_core::install_crypto_provider();
    let cli = match parse_args(std::env::args().skip(1)) {
        Ok(cli) => cli,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };
    if cli.version {
        println!("{VERSION}");
        return ExitCode::SUCCESS;
    }
    if cli.help {
        println!(
            "usage: mcp-gateway [--config PATH] [--stdio] [--version]\n\
             MCP gateway (Rust)"
        );
        return ExitCode::SUCCESS;
    }
    let path = match cli.config {
        Some(path) => path,
        None => match gateway_core::paths::default_config_path() {
            Ok(path) => path,
            Err(err) => {
                eprintln!("configuration: {err}");
                return ExitCode::FAILURE;
            }
        },
    };
    let raw = match std::fs::read(&path) {
        Ok(raw) => raw,
        Err(err) => {
            eprintln!("configuration {}: {err}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let cfg = match config::parse(&raw) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("configuration {}: {err}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let reg = build_registry(&cfg);
    let upload_dir = match upload::default_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("upload cache: {err}");
            return ExitCode::FAILURE;
        }
    };
    let store = Arc::new(upload::Store::new(upload_dir, cfg.upload_ttl));
    let uploads = match upload::UploadResolver::new(Arc::clone(&store), Arc::clone(&reg)) {
        Ok(uploads) => Arc::new(uploads),
        Err(err) => {
            eprintln!("upload client: {err}");
            return ExitCode::FAILURE;
        }
    };
    let manager = Arc::new(ConfigManager::new(
        path.clone(),
        cfg.clone(),
        raw,
        Arc::clone(&reg),
        ManagerOptions::default(),
    ));
    let ct = CancellationToken::new();
    spawn_signal_task(ct.clone());
    reg.start();
    store.start(ct.clone());
    manager.start(ct.clone());

    let result = if cli.stdio {
        run_stdio(
            &cfg,
            Arc::clone(&manager),
            Arc::clone(&reg),
            Arc::clone(&uploads),
            ct.clone(),
        )
        .await
    } else {
        run_http(
            &cfg,
            Arc::clone(&manager),
            Arc::clone(&reg),
            Arc::clone(&store),
            uploads,
            ct.clone(),
        )
        .await
    };
    ct.cancel();
    reg.close().await;
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mcp-gateway: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Cli, String> {
        parse_args(list.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_cli_flags() {
        let cli = args(&["--config", "/tmp/c.json", "--stdio"]).unwrap();
        assert_eq!(cli.config, Some(PathBuf::from("/tmp/c.json")));
        assert!(cli.stdio);
        assert!(!cli.version);
        assert!(args(&["--version"]).unwrap().version);
        assert!(args(&["--help"]).unwrap().help);
        assert!(args(&["--bogus"]).is_err());
        assert!(args(&["--config"]).is_err());
    }

    #[test]
    fn checks_mcp_token_constant_time_style() {
        assert!(authorized_header(None, ""));
        assert!(authorized_header(None, "secret") == false);
        assert!(!authorized_header(Some("Bearer wrong"), "secret"));
        assert!(!authorized_header(Some("secret-long"), "secret"));
        assert!(authorized_header(Some("Bearer secret"), "secret"));
        assert!(authorized_header(Some("secret"), "secret"));
    }
}
