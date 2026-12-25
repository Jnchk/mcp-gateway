use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Deserializer};
use url::Url;

const DEFAULT_PATH: &str = "/mcp";
const DEFAULT_LISTEN: &str = "127.0.0.1:8930";
const DEFAULT_MAX_UPLOAD: i64 = 25 << 20;
const DEFAULT_IDLE: Duration = Duration::from_secs(60);
const DEFAULT_CONNECT: Duration = Duration::from_secs(10);
const DEFAULT_CALL: Duration = Duration::from_secs(120);
const DEFAULT_SCHEMA_TTL: Duration = Duration::from_secs(300);
pub const DEFAULT_MAX_TOOL_PAGES: usize = 100;
const DEFAULT_UPLOAD_TTL: Duration = Duration::from_secs(900);
const DEFAULT_UPLOAD_REQUIRES_ANY: [&str; 2] = ["create_issue", "update_issue"];

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("read config: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid config JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unset environment variable(s): {0}")]
    MissingEnv(String),
    #[error("{0}")]
    Invalid(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Management {
    #[serde(default)]
    pub listen: Vec<String>,
    #[serde(default)]
    pub token: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UploadPolicy {
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    pub transport: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub upload: Option<UploadPolicy>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
    #[serde(default, deserialize_with = "de_opt_duration")]
    pub idle_timeout: Option<Duration>,
    #[serde(default)]
    pub upload_requires_any: Option<Vec<String>>,
}

impl Upstream {
    pub fn upload_requires_any(&self) -> Vec<String> {
        match &self.upload_requires_any {
            Some(v) => v.clone(),
            None => DEFAULT_UPLOAD_REQUIRES_ANY
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }

    /// Effective idle timeout, falling back to the global value when unset/zero.
    pub fn effective_idle_timeout(&self, global: Duration) -> Duration {
        match self.idle_timeout {
            Some(d) if !d.is_zero() => d,
            _ => global,
        }
    }

}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub listen: Vec<String>,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub token: String,
    #[serde(default = "default_idle", deserialize_with = "de_duration")]
    pub idle_timeout: Duration,
    #[serde(default = "default_connect", deserialize_with = "de_duration")]
    pub connect_timeout: Duration,
    #[serde(default = "default_call", deserialize_with = "de_duration")]
    pub call_timeout: Duration,
    #[serde(default = "default_schema_ttl", deserialize_with = "de_duration")]
    pub schema_ttl: Duration,
    #[serde(default = "default_max_tool_pages")]
    pub max_tool_pages: usize,
    #[serde(default)]
    pub max_upload: i64,
    #[serde(default = "default_upload_ttl", deserialize_with = "de_duration")]
    pub upload_ttl: Duration,
    #[serde(default)]
    pub management: Management,
    #[serde(default)]
    pub servers: BTreeMap<String, Upstream>,
}

pub fn load(path: &Path) -> Result<Config, ConfigError> {
    let data = std::fs::read(path)?;
    parse(&data)
}

pub fn parse(data: &[u8]) -> Result<Config, ConfigError> {
    let mut cfg: Config = serde_json::from_slice(data)?;
    cfg.expand_env()?;
    cfg.apply_defaults();
    cfg.validate()?;
    Ok(cfg)
}

impl Config {
    pub fn listen_addrs(&self) -> Vec<String> {
        split_addrs(&self.listen)
    }

    pub fn management_addrs(&self) -> Vec<String> {
        split_addrs(&self.management.listen)
    }

    fn expand_env(&mut self) -> Result<(), ConfigError> {
        let mut missing = BTreeSet::new();
        for entry in &mut self.listen {
            *entry = expand(entry, &mut missing);
        }
        self.token = expand(&self.token, &mut missing);
        self.management.token = expand(&self.management.token, &mut missing);
        for entry in &mut self.management.listen {
            *entry = expand(entry, &mut missing);
        }
        for server in self.servers.values_mut() {
            server.url = expand(&server.url, &mut missing);
            if let Some(policy) = &mut server.upload {
                policy.url = expand(&policy.url, &mut missing);
            }
            server.cwd = expand(&server.cwd, &mut missing);
            for arg in &mut server.command {
                *arg = expand(arg.as_str(), &mut missing);
            }
            for value in server.headers.values_mut() {
                *value = expand(value.as_str(), &mut missing);
            }
            for value in server.env.values_mut() {
                *value = expand(value.as_str(), &mut missing);
            }
        }
        if !missing.is_empty() {
            return Err(ConfigError::MissingEnv(
                missing.into_iter().collect::<Vec<_>>().join(", "),
            ));
        }
        Ok(())
    }

    fn apply_defaults(&mut self) {
        if self.path.is_empty() {
            self.path = DEFAULT_PATH.to_string();
        }
        if self.max_upload <= 0 {
            self.max_upload = DEFAULT_MAX_UPLOAD;
        }
        if self.listen.is_empty() {
            self.listen = vec![DEFAULT_LISTEN.to_string()];
        }
        if self.idle_timeout.is_zero() {
            self.idle_timeout = DEFAULT_IDLE;
        }
        if self.connect_timeout.is_zero() {
            self.connect_timeout = DEFAULT_CONNECT;
        }
        if self.call_timeout.is_zero() {
            self.call_timeout = DEFAULT_CALL;
        }
        if self.schema_ttl.is_zero() {
            self.schema_ttl = DEFAULT_SCHEMA_TTL;
        }
        if self.max_tool_pages == 0 {
            self.max_tool_pages = DEFAULT_MAX_TOOL_PAGES;
        }
        if self.upload_ttl.is_zero() {
            self.upload_ttl = DEFAULT_UPLOAD_TTL;
        }
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let addrs = self.listen_addrs();
        if addrs.is_empty() {
            return Err(ConfigError::Invalid(
                "listen contains no addresses".to_string(),
            ));
        }
        let mut non_loopback = None;
        for addr in &addrs {
            if let Err(err) = split_host_port(addr) {
                return Err(ConfigError::Invalid(format!("listen {addr:?}: {err}")));
            }
            if non_loopback.is_none() && !is_loopback(addr) {
                non_loopback = Some(addr.clone());
            }
        }
        if self.token.is_empty() {
            if let Some(addr) = non_loopback {
                return Err(ConfigError::Invalid(format!(
                    "listen includes non-loopback {addr:?}: set token"
                )));
            }
        }
        let mgmt_addrs = self.management_addrs();
        if !mgmt_addrs.is_empty() {
            if self.management.token.is_empty() {
                return Err(ConfigError::Invalid(
                    "management.listen is set but management.token is empty".to_string(),
                ));
            }
            for addr in &mgmt_addrs {
                if let Err(err) = split_host_port(addr) {
                    return Err(ConfigError::Invalid(format!(
                        "management listen {addr:?}: {err}"
                    )));
                }
            }
        }
        if !self.path.starts_with('/') {
            return Err(ConfigError::Invalid(
                "path must start with /".to_string(),
            ));
        }
        if self.path.contains(['{', '}', '*']) || self.path.starts_with("/upload/") {
            return Err(ConfigError::Invalid(
                "path must not contain route wildcards or conflict with /upload/<server>".to_string(),
            ));
        }
        if self.servers.is_empty() {
            return Err(ConfigError::Invalid("servers is empty".to_string()));
        }
        for (name, server) in &self.servers {
            if name.trim().is_empty() {
                return Err(ConfigError::Invalid("server name is empty".to_string()));
            }
            match server.transport.as_str() {
                "http" => {
                    let ok = Url::parse(&server.url)
                        .map(|u| (u.scheme() == "http" || u.scheme() == "https") && u.host().is_some())
                        .unwrap_or(false);
                    if !ok {
                        return Err(ConfigError::Invalid(format!(
                            "server {name:?}: url must be an absolute http(s) URL"
                        )));
                    }
                }
                "stdio" => {
                    if server.command.is_empty() {
                        return Err(ConfigError::Invalid(format!(
                            "server {name:?}: command is required for stdio"
                        )));
                    }
                }
                other => {
                    return Err(ConfigError::Invalid(format!(
                        "server {name:?}: transport must be http or stdio, got {other:?}"
                    )));
                }
            }
            if let Some(policy) = &server.upload {
                match policy.mode.as_str() {
                    "http_upload" | "inline_base64" | "inline_text" | "local_path" => {}
                    "" => {
                        return Err(ConfigError::Invalid(format!(
                            "server {name:?}: upload.mode is required when upload is set"
                        )));
                    }
                    other => {
                        return Err(ConfigError::Invalid(format!(
                            "server {name:?}: upload.mode must be http_upload, inline_base64, inline_text or local_path, got {other:?}"
                        )));
                    }
                }
                if !policy.url.is_empty() {
                    let ok = Url::parse(&policy.url)
                        .map(|u| (u.scheme() == "http" || u.scheme() == "https") && u.host().is_some())
                        .unwrap_or(false);
                    if !ok {
                        return Err(ConfigError::Invalid(format!(
                            "server {name:?}: upload.url must be an absolute http(s) URL"
                        )));
                    }
                }
                if policy.mode == "http_upload" && policy.url.is_empty() {
                    return Err(ConfigError::Invalid(format!(
                        "server {name:?}: http_upload requires upload.url as an absolute http(s) URL"
                    )));
                }
            }
        }
        Ok(())
    }
}

fn split_addrs(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .flat_map(|entry| entry.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn split_host_port(addr: &str) -> Result<(&str, &str), String> {
    if let Some(rest) = addr.strip_prefix('[') {
        let (host, rest) = rest
            .split_once("]:")
            .ok_or_else(|| "missing port in address".to_string())?;
        if rest.is_empty() {
            return Err("missing port in address".to_string());
        }
        return Ok((host, rest));
    }
    let (host, port) = addr
        .rsplit_once(':')
        .ok_or_else(|| "missing port in address".to_string())?;
    if port.is_empty() {
        return Err("missing port in address".to_string());
    }
    Ok((host, port))
}

fn is_loopback(addr: &str) -> bool {
    let Ok((host, _)) = split_host_port(addr) else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false)
}

fn expand(input: &str, missing: &mut BTreeSet<String>) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            if let Some(rel_end) = input[i + 2..].find('}') {
                let name = &input[i + 2..i + 2 + rel_end];
                match std::env::var(name) {
                    Ok(value) => out.push_str(&value),
                    Err(_) => {
                        missing.insert(name.to_string());
                    }
                }
                i = i + 2 + rel_end + 1;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn default_idle() -> Duration {
    DEFAULT_IDLE
}
fn default_connect() -> Duration {
    DEFAULT_CONNECT
}
fn default_call() -> Duration {
    DEFAULT_CALL
}
fn default_schema_ttl() -> Duration {
    DEFAULT_SCHEMA_TTL
}
fn default_max_tool_pages() -> usize {
    DEFAULT_MAX_TOOL_PAGES
}
fn default_upload_ttl() -> Duration {
    DEFAULT_UPLOAD_TTL
}

fn de_duration<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    let raw = String::deserialize(d)?;
    parse_duration(&raw).map_err(serde::de::Error::custom)
}

fn de_opt_duration<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    let raw = Option::<String>::deserialize(d)?;
    match raw {
        None => Ok(None),
        Some(s) => parse_duration(&s).map(Some).map_err(serde::de::Error::custom),
    }
}

/// Parses duration strings such as `60s`, `5m`, `10m`, `500ms`, `1h30m`.
pub fn parse_duration(input: &str) -> Result<Duration, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("duration must be a string like \"60s\"".to_string());
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut nanos: f64 = 0.0;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        if i == start {
            return Err(format!("invalid duration {input:?}"));
        }
        let number: f64 = s[start..i]
            .parse()
            .map_err(|_| format!("invalid duration {input:?}"))?;
        let unit_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_digit() && bytes[i] != b'.' {
            i += 1;
        }
        let unit = &s[unit_start..i];
        let factor = match unit {
            "ns" => 1.0,
            "us" | "µs" | "μs" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            "m" => 60.0 * 1e9,
            "h" => 3600.0 * 1e9,
            _ => return Err(format!("unknown duration unit {unit:?} in {input:?}")),
        };
        nanos += number * factor;
    }
    if !nanos.is_finite() || nanos < 0.0 || nanos > u64::MAX as f64 {
        return Err(format!("invalid duration {input:?}"));
    }
    Ok(Duration::from_nanos(nanos as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"{
      "servers": {"redmine": {"transport": "http", "url": "http://127.0.0.1:8888/mcp"}}
    }"#;

    #[test]
    fn defaults() {
        let cfg = parse(MINIMAL.as_bytes()).unwrap();
        assert_eq!(cfg.path, "/mcp");
        assert_eq!(cfg.listen_addrs(), vec!["127.0.0.1:8930"]);
        assert_eq!(cfg.max_upload, 25 << 20);
        assert_eq!(cfg.idle_timeout, Duration::from_secs(60));
        assert_eq!(cfg.connect_timeout, Duration::from_secs(10));
        assert_eq!(cfg.call_timeout, Duration::from_secs(120));
        assert_eq!(cfg.schema_ttl, Duration::from_secs(300));
        assert_eq!(cfg.max_tool_pages, 100);
    }

    #[test]
    fn max_tool_pages_setting() {
        let body = r#"{
          "max_tool_pages": 250,
          "servers": {"a": {"transport": "http", "url": "http://h"}}
        }"#;
        assert_eq!(parse(body.as_bytes()).unwrap().max_tool_pages, 250);
        let body = r#"{
          "max_tool_pages": 0,
          "servers": {"a": {"transport": "http", "url": "http://h"}}
        }"#;
        assert_eq!(parse(body.as_bytes()).unwrap().max_tool_pages, 100);
    }

    #[test]
    fn rejects_unknown_fields_and_invalid_config() {
        let cases: [(&str, &str); 10] = [
            (
                r#"{"servers":{"a":{"transport":"http","url":"http://h"}},"bogus":1}"#,
                "unknown field",
            ),
            (r#"{"servers":{}}"#, "servers is empty"),
            (
                r#"{"servers":{"a":{"transport":"sse","url":"http://h"}}}"#,
                "transport must be",
            ),
            (
                r#"{"servers":{"a":{"transport":"http","url":"localhost:1"}}}"#,
                "absolute http(s)",
            ),
            (
                r#"{"servers":{"a":{"transport":"stdio"}}}"#,
                "command is required",
            ),
            (
                r#"{"listen":["0.0.0.0:9"],"servers":{"a":{"transport":"http","url":"http://h"}}}"#,
                "non-loopback",
            ),
            (
                r#"{"path":"mcp","servers":{"a":{"transport":"http","url":"http://h"}}}"#,
                "path must",
            ),
            (
                r#"{"path":"/upload/{server}","servers":{"a":{"transport":"http","url":"http://h"}}}"#,
                "path must",
            ),
            (
                r#"{"path":"/api/{x}","servers":{"a":{"transport":"http","url":"http://h"}}}"#,
                "path must",
            ),
            (
                r#"{"management":{"listen":["127.0.0.1:1"]},"servers":{"a":{"transport":"http","url":"http://h"}}}"#,
                "management.token",
            ),
        ];
        for (body, want) in cases {
            let err = parse(body.as_bytes()).unwrap_err().to_string();
            assert!(err.contains(want), "err {err:?} missing {want:?} for {body}");
        }
    }

    #[test]
    fn expands_env_and_rejects_missing() {
        std::env::set_var("RS_TEST_TOKEN", "s3cret");
        let body = r#"{
          "token": "${RS_TEST_TOKEN}",
          "servers": {"a": {"transport": "http", "url": "http://h",
            "headers": {"Authorization": "Bearer ${RS_TEST_TOKEN}"}}}
        }"#;
        let cfg = parse(body.as_bytes()).unwrap();
        assert_eq!(cfg.token, "s3cret");
        assert_eq!(cfg.servers["a"].headers["Authorization"], "Bearer s3cret");

        let missing = r#"{"servers":{"a":{"transport":"http","url":"http://h","headers":{"Authorization":"Bearer ${RS_NO_SUCH}"}}}}"#;
        let err = parse(missing.as_bytes()).unwrap_err().to_string();
        assert!(err.contains("RS_NO_SUCH"), "err = {err}");
    }

    #[test]
    fn management_and_per_upstream_idle() {
        std::env::set_var("RS_TEST_ADMIN", "admin-secret");
        let body = r#"{
          "management": {"listen": ["127.0.0.1:8931"], "token": "${RS_TEST_ADMIN}"},
          "servers": {"a": {"transport": "http", "url": "http://h", "idle_timeout": "10m"}}
        }"#;
        let cfg = parse(body.as_bytes()).unwrap();
        assert_eq!(cfg.management_addrs(), vec!["127.0.0.1:8931"]);
        assert_eq!(cfg.management.token, "admin-secret");
        assert_eq!(cfg.servers["a"].idle_timeout, Some(Duration::from_secs(600)));
        assert_eq!(
            cfg.servers["a"].effective_idle_timeout(cfg.idle_timeout),
            Duration::from_secs(600)
        );
        assert_eq!(
            cfg.servers["a"].upload_requires_any(),
            vec!["create_issue".to_string(), "update_issue".to_string()]
        );
    }

    #[test]
    fn upload_policy_is_explicit() {
        std::env::set_var("RS_TEST_UPLOAD_URL", "http://127.0.0.1:9999/upload");
        let body = r#"{
          "upload_ttl": "30m",
          "servers": {
            "plain": {"transport": "http", "url": "http://h/mcp"},
            "inline": {"transport": "stdio", "command": ["x"],
                       "upload": {"mode": "inline_base64"}},
            "remote": {"transport": "stdio", "command": ["x"],
                       "upload": {"mode": "http_upload", "url": "${RS_TEST_UPLOAD_URL}"}}
          }
        }"#;
        let cfg = parse(body.as_bytes()).unwrap();
        assert_eq!(cfg.upload_ttl, Duration::from_secs(1800));
        assert!(cfg.servers["plain"].upload.is_none());
        assert_eq!(
            cfg.servers["inline"].upload.as_ref().unwrap().mode,
            "inline_base64"
        );
        let remote = cfg.servers["remote"].upload.as_ref().unwrap();
        assert_eq!(remote.mode, "http_upload");
        assert_eq!(remote.url, "http://127.0.0.1:9999/upload");

        let cases = [
            (r#"{"servers":{"a":{"transport":"stdio","command":["x"],"upload":{"mode":"ftp"}}}}"#, "upload.mode"),
            (r#"{"servers":{"a":{"transport":"stdio","command":["x"],"upload":{}}}}"#, "upload.mode is required"),
            (r#"{"servers":{"a":{"transport":"stdio","command":["x"],"upload":{"mode":"http_upload"}}}}"#, "http_upload requires upload.url"),
            (r#"{"servers":{"a":{"transport":"http","url":"http://h","upload_url":"http://h/upload"}}}"#, "unknown field"),
        ];
        for (raw, want) in cases {
            let err = parse(raw.as_bytes()).unwrap_err().to_string();
            assert!(err.contains(want), "err = {err:?}, want {want:?}");
        }
    }

    #[test]
    fn duration_parser() {
        assert_eq!(parse_duration("60s").unwrap(), Duration::from_secs(60));
        assert_eq!(parse_duration("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_duration("1h30m").unwrap(), Duration::from_secs(5400));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert!(parse_duration("-1s").is_err());
        assert!(parse_duration("60").is_err());
    }
}
