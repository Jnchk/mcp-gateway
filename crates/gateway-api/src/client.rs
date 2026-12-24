use std::fmt;
use std::io::{BufRead, BufReader, Read};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;

use crate::types::{
    ConfigResponse, Event, ProbeResponse, State, StatusResponse, UpstreamListResponse,
};

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("invalid configuration: {0}")]
    Config(String),
    #[error("HTTP {status}: {message}")]
    Http {
        status: u16,
        message: String,
        config_rev: Option<u64>,
    },
    #[error("transport: {0}")]
    Transport(String),
    #[error("decode: {0}")]
    Decode(String),
}

impl ApiError {
    pub fn status(&self) -> Option<u16> {
        match self {
            ApiError::Http { status, .. } => Some(*status),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: String,
    #[serde(default)]
    config_rev: Option<u64>,
}

pub struct Client {
    base: String,
    token: String,
    agent: ureq::Agent,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never render the admin token.
        f.debug_struct("Client").field("base", &self.base).finish()
    }
}

impl Client {
    pub fn new(base_url: &str, token: impl Into<String>) -> Result<Self, ApiError> {
        let base = base_url.trim().trim_end_matches('/').to_string();
        if !(base.starts_with("http://") || base.starts_with("https://")) {
            return Err(ApiError::Config(format!(
                "management URL must start with http:// or https://: {base_url}"
            )));
        }
        let token = token.into().trim().to_string();
        if token.is_empty() {
            return Err(ApiError::Config(
                "management token is empty (set MCP_GATEWAY_ADMIN_TOKEN)".into(),
            ));
        }
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(3))
            .timeout(Duration::from_secs(120))
            .build();
        Ok(Self { base, token, agent })
    }

    pub fn base_url(&self) -> &str {
        &self.base
    }

    fn url(&self, path: &str) -> String {
        format!("{}/api/v1{}", self.base, path)
    }

    fn request(&self, method: &str, path: &str) -> ureq::Request {
        self.agent
            .request(method, &self.url(path))
            .set("Authorization", &format!("Bearer {}", self.token))
            .set("Accept", "application/json")
    }

    fn call_json<T: DeserializeOwned>(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        if_match: Option<u64>,
    ) -> Result<T, ApiError> {
        let mut req = self.request(method, path);
        if let Some(rev) = if_match {
            req = req.set("If-Match", &rev.to_string());
        }
        let result = match body {
            Some(value) => req.send_json(value.clone()),
            None => req.call(),
        };
        decode_response(result)
    }

    pub fn status(&self) -> Result<StatusResponse, ApiError> {
        self.call_json("GET", "/status", None, None)
    }

    pub fn config(&self) -> Result<ConfigResponse, ApiError> {
        self.call_json("GET", "/config", None, None)
    }

    pub fn replace_config(&self, config: &Value, if_match: Option<u64>) -> Result<State, ApiError> {
        self.call_json("PUT", "/config", Some(config), if_match)
    }

    pub fn upstreams(&self) -> Result<UpstreamListResponse, ApiError> {
        self.call_json("GET", "/upstreams", None, None)
    }

    pub fn put_upstream(
        &self,
        name: &str,
        upstream: &Value,
        if_match: Option<u64>,
    ) -> Result<State, ApiError> {
        let path = format!("/upstreams/{}", encode_segment(name));
        self.call_json("PUT", &path, Some(upstream), if_match)
    }

    pub fn delete_upstream(&self, name: &str, if_match: Option<u64>) -> Result<State, ApiError> {
        let path = format!("/upstreams/{}", encode_segment(name));
        self.call_json("DELETE", &path, None, if_match)
    }

    pub fn probe(&self, name: &str) -> Result<ProbeResponse, ApiError> {
        let path = format!("/upstreams/{}/probe", encode_segment(name));
        self.call_json("POST", &path, None, None)
    }

    pub fn reload(&self) -> Result<State, ApiError> {
        self.call_json("POST", "/reload", None, None)
    }

    /// Open the SSE event stream. The returned iterator blocks on `next()`.
    pub fn events(&self) -> Result<EventStream, ApiError> {
        let resp = self.request("GET", "/events").call().map_err(map_error)?;
        Ok(EventStream {
            reader: BufReader::new(resp.into_reader()),
        })
    }
}

fn decode_response<T: DeserializeOwned>(
    result: Result<ureq::Response, ureq::Error>,
) -> Result<T, ApiError> {
    match result {
        Ok(resp) => resp
            .into_json::<T>()
            .map_err(|e| ApiError::Decode(e.to_string())),
        Err(err) => Err(map_error(err)),
    }
}

fn map_error(err: ureq::Error) -> ApiError {
    match err {
        ureq::Error::Status(status, resp) => {
            let text = resp.into_string().unwrap_or_default();
            let body = serde_json::from_str::<ErrorBody>(&text).ok();
            let message = body
                .as_ref()
                .map(|b| b.error.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or(text);
            ApiError::Http {
                status,
                message,
                config_rev: body.and_then(|b| b.config_rev),
            }
        }
        ureq::Error::Transport(t) => ApiError::Transport(t.to_string()),
    }
}

fn encode_segment(s: &str) -> String {
    // Upstream names are simple identifiers; percent-encode anything else.
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub struct EventStream {
    reader: BufReader<Box<dyn Read + Send + Sync + 'static>>,
}

impl EventStream {
    fn next_event(&mut self) -> Result<Option<Event>, ApiError> {
        let mut data = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            let n = self
                .reader
                .read_line(&mut line)
                .map_err(|e| ApiError::Transport(e.to_string()))?;
            if n == 0 {
                return Ok(None);
            }
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if data.is_empty() {
                    continue;
                }
                let event = serde_json::from_str::<Event>(&data)
                    .map_err(|e| ApiError::Decode(format!("SSE event: {e}")))?;
                return Ok(Some(event));
            }
            if let Some(rest) = trimmed.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.trim_start());
            }
        }
    }
}

impl Iterator for EventStream {
    type Item = Result<Event, ApiError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.next_event() {
            Ok(Some(ev)) => Some(Ok(ev)),
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_segment_escapes_reserved_chars() {
        assert_eq!(encode_segment("redmine-sh"), "redmine-sh");
        assert_eq!(encode_segment("a/b c"), "a%2Fb%20c");
    }

    #[test]
    fn client_rejects_bad_url_and_empty_token() {
        assert!(Client::new("ftp://x", "t").is_err());
        assert!(Client::new("http://127.0.0.1:8931", "  ").is_err());
        let ok = Client::new("http://127.0.0.1:8931/", "secret").unwrap();
        assert_eq!(ok.base_url(), "http://127.0.0.1:8931");
    }
}
