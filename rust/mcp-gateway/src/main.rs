//! CLI shell for the Rust mcp-gateway (scaffold; not deployed yet).
//! Current milestone: load and validate the same config.json as the Go gateway.

use std::path::PathBuf;
use std::process::ExitCode;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() -> ExitCode {
    let mut config: Option<PathBuf> = None;
    let mut stdio = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                println!("{VERSION}");
                return ExitCode::SUCCESS;
            }
            "--stdio" => stdio = true,
            "--config" | "-c" => {
                let Some(value) = args.next() else {
                    eprintln!("--config requires a path");
                    return ExitCode::from(2);
                };
                config = Some(PathBuf::from(value));
            }
            "--help" | "-h" => {
                println!(
                    "usage: mcp-gateway [--config PATH] [--stdio] [--version]\n\
                     MCP gateway (Rust scaffold, not deployed yet)"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }
    let path = config.unwrap_or_else(default_config_path);
    let cfg = match gateway_core::config::load(&path) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("configuration {}: {err}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let names: Vec<&str> = cfg.servers.keys().map(String::as_str).collect();
    eprintln!(
        "mcp-gateway (rust) {VERSION}: config ok ({} upstream(s): {}, path={}, transport={})",
        names.len(),
        names.join(", "),
        cfg.path,
        if stdio { "stdio" } else { "http" }
    );
    eprintln!("runtime (MCP transport, registry, management API) is the next milestone");
    ExitCode::SUCCESS
}

fn default_config_path() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("mcp-gateway/config.json");
        }
    }
    let home = std::env::var("HOME").unwrap_or_default();
    PathBuf::from(home).join(".config/mcp-gateway/config.json")
}
