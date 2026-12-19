use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerState {
    Up,
    Idle,
    Down,
    Unknown,
}

impl<'de> Deserialize<'de> for ServerState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            "up" => ServerState::Up,
            "idle" => ServerState::Idle,
            "down" => ServerState::Down,
            _ => ServerState::Unknown,
        })
    }
}

impl ServerState {
    pub fn as_str(self) -> &'static str {
        match self {
            ServerState::Up => "up",
            ServerState::Idle => "idle",
            ServerState::Down => "down",
            ServerState::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerStatus {
    pub name: String,
    #[serde(default)]
    pub transport: String,
    #[serde(default = "default_state")]
    pub state: ServerState,
    #[serde(default)]
    pub tools: u64,
    #[serde(default)]
    pub latency_ms: Option<i64>,
    #[serde(default)]
    pub last_ok: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub retry_in_s: u64,
}

fn default_state() -> ServerState {
    ServerState::Unknown
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub config_rev: u64,
    #[serde(default)]
    pub reload_error: Option<String>,
    #[serde(default)]
    pub restart_required: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusResponse {
    #[serde(default)]
    pub generated_at: String,
    pub config_rev: u64,
    #[serde(default)]
    pub reload_error: Option<String>,
    #[serde(default)]
    pub restart_required: bool,
    #[serde(default)]
    pub servers: Vec<ServerStatus>,
}

impl StatusResponse {
    pub fn state(&self) -> State {
        State {
            config_rev: self.config_rev,
            reload_error: self.reload_error.clone(),
            restart_required: self.restart_required,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigResponse {
    #[serde(flatten)]
    pub state: State,
    pub config: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Diff {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub time: String,
    #[serde(default)]
    pub config_rev: u64,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub restart_required: bool,
    #[serde(default)]
    pub changes: Option<Diff>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpstreamItem {
    pub name: String,
    #[serde(default)]
    pub config: Value,
    pub status: ServerStatus,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpstreamListResponse {
    #[serde(flatten)]
    pub state: State,
    #[serde(default)]
    pub upstreams: Vec<UpstreamItem>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeResponse {
    pub name: String,
    pub tools: u64,
    pub status: ServerStatus,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_management_status_payload() {
        let raw = r#"{
          "generated_at": "2026-12-19T08:00:00Z",
          "config_rev": 3,
          "reload_error": null,
          "restart_required": false,
          "servers": [
            {"name":"redmine","transport":"http","state":"up","tools":9,
             "latency_ms":12,"last_ok":"2026-12-19T07:59:58Z","last_error":null,"retry_in_s":0},
            {"name":"mystery","state":"exploded","extra":true}
          ]
        }"#;
        let status: StatusResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(status.config_rev, 3);
        assert_eq!(status.servers.len(), 2);
        assert_eq!(status.servers[0].state, ServerState::Up);
        assert_eq!(status.servers[1].state, ServerState::Unknown);
        assert_eq!(status.servers[1].tools, 0);
    }

    #[test]
    fn parses_sse_event_payload() {
        let raw = r#"{
          "type":"config.reloaded","time":"2026-12-19T08:00:00Z","config_rev":4,
          "restart_required":false,"changes":{"added":["beta"]}
        }"#;
        let ev: Event = serde_json::from_str(raw).unwrap();
        assert_eq!(ev.kind, "config.reloaded");
        assert_eq!(ev.config_rev, 4);
        let changes = ev.changes.unwrap();
        assert_eq!(changes.added, vec!["beta"]);
        assert!(changes.changed.is_empty());
    }
}
