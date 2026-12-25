//! Management plane: config hot reload, raw config store, API v1 and SSE.
//! Contract: `docs/02_management_api.md`.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use bytes::Bytes as AxumBytes;
use gateway_api::{
    ConfigResponse, Diff, Event, ProbeResponse, ServerState, ServerStatus, State as ApiState,
    StatusResponse, UpstreamItem, UpstreamListResponse,
};
use serde_json::{json, Map, Value};
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

use crate::config::{self, Config};
use crate::registry::{Registry, Snapshot, UpstreamState};

const MAX_CONFIG_BODY: usize = 1 << 20;
const EVENT_CHANNEL_CAPACITY: usize = 32;

#[derive(Debug, Clone)]
pub struct ManagerOptions {
    pub watch_interval: Duration,
}

impl Default for ManagerOptions {
    fn default() -> Self {
        Self {
            watch_interval: Duration::from_millis(500),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AdminError {
    #[error("config_rev conflict: current revision is {current}")]
    Conflict { current: u64 },
    #[error("{0}")]
    Validation(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0}")]
    Io(String),
}

struct ManagerState {
    raw: Vec<u8>,
    last_seen: Vec<u8>,
    cfg: Config,
    start_cfg: Config,
    rev: u64,
    reload_err: Option<String>,
}

/// Owns the raw config file, hot reload state and the registry update.
pub struct ConfigManager {
    path: PathBuf,
    registry: Arc<Registry>,
    opts: ManagerOptions,
    reload_lock: Mutex<()>,
    state: Mutex<ManagerState>,
    events: broadcast::Sender<Event>,
}

impl ConfigManager {
    pub fn new(
        path: impl Into<PathBuf>,
        initial: Config,
        raw: Vec<u8>,
        registry: Arc<Registry>,
        opts: ManagerOptions,
    ) -> Self {
        let mut opts = opts;
        if opts.watch_interval.is_zero() {
            opts.watch_interval = Duration::from_millis(500);
        }
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let state = ManagerState {
            last_seen: raw.clone(),
            raw,
            cfg: initial.clone(),
            start_cfg: initial,
            rev: 1,
            reload_err: None,
        };
        Self {
            path: path.into(),
            registry,
            opts,
            reload_lock: Mutex::new(()),
            state: Mutex::new(state),
            events,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    pub fn state(&self) -> ApiState {
        let st = self.state.lock().unwrap();
        self.state_locked(&st)
    }

    fn state_locked(&self, st: &ManagerState) -> ApiState {
        ApiState {
            config_rev: st.rev,
            reload_error: st.reload_err.clone(),
            restart_required: !process_fields_equal(&st.start_cfg, &st.cfg),
        }
    }

    pub fn raw_config(&self) -> (Vec<u8>, ApiState) {
        let st = self.state.lock().unwrap();
        (st.raw.clone(), self.state_locked(&st))
    }

    fn publish(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// Watch the config file until `ct` is cancelled.
    pub fn start(self: &Arc<Self>, ct: CancellationToken) {
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(mgr.opts.watch_interval);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ct.cancelled() => break,
                    _ = ticker.tick() => mgr.check_file(),
                }
            }
        });
    }

    fn check_file(&self) {
        let _guard = self.reload_lock.lock().unwrap();
        match std::fs::read(&self.path) {
            Ok(data) => {
                {
                    let st = self.state.lock().unwrap();
                    if st.last_seen == data {
                        return;
                    }
                }
                let _ = self.apply_bytes_locked(data);
            }
            Err(err) => self.note_read_error_locked(err),
        }
    }

    fn note_read_error_locked(&self, err: std::io::Error) {
        let msg = format!("read config: {err}");
        let changed = {
            let mut st = self.state.lock().unwrap();
            if st.reload_err.as_deref() == Some(msg.as_str()) {
                false
            } else {
                st.reload_err = Some(msg.clone());
                st.last_seen.clear();
                true
            }
        };
        if changed {
            let rev = self.state().config_rev;
            self.publish(Event {
                kind: "config.reload_failed".into(),
                time: now_rfc3339(),
                config_rev: rev,
                error: Some(msg),
                restart_required: false,
                changes: None,
            });
        }
    }

    /// Re-read the file immediately. Keeps the old config on parse failure.
    pub fn reload(&self) -> Result<ApiState, String> {
        let _guard = self.reload_lock.lock().unwrap();
        let data = match std::fs::read(&self.path) {
            Ok(data) => data,
            Err(err) => {
                let msg = format!("read config: {err}");
                self.note_read_error_locked(err);
                return Err(msg);
            }
        };
        {
            let st = self.state.lock().unwrap();
            if st.raw == data && st.reload_err.is_none() {
                return Ok(self.state_locked(&st));
            }
        }
        self.apply_bytes_locked(data)
    }

    /// Caller holds `reload_lock`.
    fn apply_bytes_locked(&self, data: Vec<u8>) -> Result<ApiState, String> {
        match config::parse(&data) {
            Ok(parsed) => Ok(self.accept_locked(data, parsed)),
            Err(err) => {
                let msg = err.to_string();
                let rev = {
                    let mut st = self.state.lock().unwrap();
                    st.last_seen = data;
                    st.reload_err = Some(msg.clone());
                    st.rev
                };
                self.publish(Event {
                    kind: "config.reload_failed".into(),
                    time: now_rfc3339(),
                    config_rev: rev,
                    error: Some(msg.clone()),
                    restart_required: false,
                    changes: None,
                });
                Err(msg)
            }
        }
    }

    /// Caller holds `reload_lock`.
    fn accept_locked(&self, data: Vec<u8>, parsed: Config) -> ApiState {
        let diff = self.registry.update(&parsed);
        let state = {
            let mut st = self.state.lock().unwrap();
            st.raw = data.clone();
            st.last_seen = data;
            st.cfg = parsed;
            st.rev += 1;
            st.reload_err = None;
            self.state_locked(&st)
        };
        self.publish(Event {
            kind: "config.reloaded".into(),
            time: now_rfc3339(),
            config_rev: state.config_rev,
            error: None,
            restart_required: state.restart_required,
            changes: Some(Diff {
                added: diff.added,
                changed: diff.changed,
                removed: diff.removed,
            }),
        });
        state
    }

    pub fn replace_config(&self, data: &[u8], if_match: Option<u64>) -> Result<ApiState, AdminError> {
        let mut data = data.to_vec();
        while data.last().is_some_and(|b| b.is_ascii_whitespace()) {
            data.pop();
        }
        data.push(b'\n');
        let _guard = self.reload_lock.lock().unwrap();
        {
            let st = self.state.lock().unwrap();
            if let Some(expected) = if_match {
                if expected != st.rev {
                    return Err(AdminError::Conflict { current: st.rev });
                }
            }
        }
        let parsed = config::parse(&data).map_err(|e| AdminError::Validation(e.to_string()))?;
        self.write_config(&data).map_err(|e| AdminError::Io(e.to_string()))?;
        Ok(self.accept_locked(data, parsed))
    }

    pub fn update_upstream(
        &self,
        name: &str,
        raw: &[u8],
        if_match: Option<u64>,
    ) -> Result<ApiState, AdminError> {
        if name.is_empty() {
            return Err(AdminError::InvalidRequest(
                "upstream name is required".into(),
            ));
        }
        let value: Value = serde_json::from_slice(raw)
            .map_err(|e| AdminError::Validation(format!("upstream {name:?}: {e}")))?;
        let Value::Object(obj) = value else {
            return Err(AdminError::Validation(format!(
                "upstream {name:?} config must be a JSON object"
            )));
        };
        let name = name.to_string();
        self.mutate(if_match, move |doc| {
            let servers = doc
                .entry("servers".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            let Some(servers) = servers.as_object_mut() else {
                return Err(AdminError::Validation(
                    "servers must be a JSON object".into(),
                ));
            };
            servers.insert(name.clone(), Value::Object(obj));
            Ok(())
        })
    }

    pub fn delete_upstream(
        &self,
        name: &str,
        if_match: Option<u64>,
    ) -> Result<ApiState, AdminError> {
        let name = name.to_string();
        self.mutate(if_match, move |doc| {
            let Some(servers) = doc.get_mut("servers").and_then(Value::as_object_mut) else {
                return Err(AdminError::NotFound(format!("upstream {name:?} not found")));
            };
            if servers.remove(&name).is_none() {
                return Err(AdminError::NotFound(format!("upstream {name:?} not found")));
            }
            Ok(())
        })
    }

    fn mutate<F>(&self, if_match: Option<u64>, f: F) -> Result<ApiState, AdminError>
    where
        F: FnOnce(&mut Map<String, Value>) -> Result<(), AdminError>,
    {
        let _guard = self.reload_lock.lock().unwrap();
        let raw = {
            let st = self.state.lock().unwrap();
            if let Some(expected) = if_match {
                if expected != st.rev {
                    return Err(AdminError::Conflict { current: st.rev });
                }
            }
            st.raw.clone()
        };
        let mut value: Value = serde_json::from_slice(&raw)
            .map_err(|e| AdminError::Validation(format!("current config is invalid JSON: {e}")))?;
        let Some(doc) = value.as_object_mut() else {
            return Err(AdminError::Validation(
                "config root must be a JSON object".into(),
            ));
        };
        f(doc)?;
        let mut data = serde_json::to_vec_pretty(&value)
            .map_err(|e| AdminError::Validation(e.to_string()))?;
        data.push(b'\n');
        let parsed = config::parse(&data).map_err(|e| AdminError::Validation(e.to_string()))?;
        self.write_config(&data).map_err(|e| AdminError::Io(e.to_string()))?;
        Ok(self.accept_locked(data, parsed))
    }

    fn write_config(&self, data: &[u8]) -> std::io::Result<()> {
        let path = &self.path;
        let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let mode = std::fs::metadata(path).map(|m| m.permissions()).ok();
        let seq = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
        let tmp = dir.join(format!(".config-{}-{seq}.tmp", std::process::id()));
        {
            let mut file = std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&tmp)?;
            if let Some(mode) = mode {
                std::fs::set_permissions(&tmp, mode)?;
            } else {
                set_private_mode(&tmp)?;
            }
            std::io::Write::write_all(&mut file, data)?;
            file.sync_all()?;
        }
        if let Err(err) = replace_file(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        #[cfg(unix)]
        if let Ok(dir) = std::fs::File::open(dir) {
            let _ = dir.sync_all();
        }
        Ok(())
    }
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn replace_file(tmp: &Path, path: &Path) -> std::io::Result<()> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let backup = path.with_extension(format!("bak-{}-{seq}", std::process::id()));
    replace_file_with(tmp, path, &backup, |from, to| std::fs::rename(from, to))
}

fn replace_file_with<F>(
    tmp: &Path,
    path: &Path,
    backup: &Path,
    mut rename: F,
) -> std::io::Result<()>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    match rename(tmp, path) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            if !path.exists() {
                return Err(first_err);
            }
            rename(path, backup)?;
            match rename(tmp, path) {
                Ok(()) => {
                    let _ = std::fs::remove_file(backup);
                    Ok(())
                }
                Err(err) => match rename(backup, path) {
                    Ok(()) => Err(err),
                    Err(restore_err) => Err(std::io::Error::new(
                        restore_err.kind(),
                        format!(
                            "replace {} failed ({err}); restoring backup {} also failed ({restore_err})",
                            path.display(),
                            backup.display()
                        ),
                    )),
                },
            }
        }
    }
}

#[cfg(unix)]
fn set_private_mode(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_private_mode(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

fn process_fields_equal(a: &Config, b: &Config) -> bool {
    let mut a = a.clone();
    let mut b = b.clone();
    a.servers.clear();
    b.servers.clear();
    a == b
}

fn now_rfc3339() -> String {
    rfc3339(SystemTime::now())
}

pub(crate) fn rfc3339(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (y, mo, d) = civil_from_days(days);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let mut y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    if m <= 2 {
        y += 1;
    }
    (y, m, d)
}

fn server_state(state: UpstreamState) -> ServerState {
    match state {
        UpstreamState::Up => ServerState::Up,
        UpstreamState::Idle => ServerState::Idle,
        UpstreamState::Down => ServerState::Down,
        UpstreamState::Unknown => ServerState::Unknown,
    }
}

fn server_status(snapshot: Snapshot) -> ServerStatus {
    ServerStatus {
        name: snapshot.name,
        transport: snapshot.transport,
        state: server_state(snapshot.state),
        tools: snapshot.tools as u64,
        latency_ms: snapshot.latency_ms,
        last_ok: snapshot.last_ok.map(rfc3339),
        last_error: snapshot.last_error,
        retry_in_s: snapshot.retry_in_s,
    }
}

fn all_server_statuses(registry: &Registry) -> Vec<ServerStatus> {
    registry
        .snapshot()
        .into_iter()
        .map(server_status)
        .collect()
}

fn build_status(manager: &ConfigManager) -> StatusResponse {
    let state = manager.state();
    StatusResponse {
        generated_at: now_rfc3339(),
        config_rev: state.config_rev,
        reload_error: state.reload_error,
        restart_required: state.restart_required,
        servers: all_server_statuses(manager.registry()),
    }
}

// ---------------------------------------------------------------------------
// HTTP management API
// ---------------------------------------------------------------------------

struct AdminState {
    manager: Arc<ConfigManager>,
    token: String,
}

/// Build the `/api/v1/*` management router with admin bearer auth.
pub fn router(manager: Arc<ConfigManager>, token: impl Into<String>) -> Router {
    let state = Arc::new(AdminState {
        manager,
        token: token.into(),
    });
    Router::new()
        .route("/api/v1/status", get(get_status))
        .route("/api/v1/config", get(get_config).put(put_config))
        .route("/api/v1/upstreams", get(list_upstreams))
        .route(
            "/api/v1/upstreams/{name}",
            put(put_upstream).delete(delete_upstream),
        )
        .route("/api/v1/upstreams/{name}/probe", post(probe_upstream))
        .route("/api/v1/reload", post(reload))
        .route("/api/v1/events", get(events))
        .layer(DefaultBodyLimit::max(MAX_CONFIG_BODY))
        .with_state(Arc::clone(&state))
        .layer(middleware::from_fn_with_state(state, require_admin))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn require_admin(
    State(state): State<Arc<AdminState>>,
    req: Request,
    next: Next,
) -> Response {
    if state.token.is_empty() {
        return json_error(StatusCode::NOT_FOUND, "management API disabled");
    }
    let got = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .strip_prefix("Bearer ")
        .unwrap_or_else(|| {
            req.headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
        });
    if !constant_time_eq(got.as_bytes(), state.token.as_bytes()) {
        return json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    next.run(req).await
}

fn json_response<T: serde::Serialize>(status: StatusCode, body: T) -> Response {
    (status, Json(body)).into_response()
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    json_response(status, json!({ "error": message.into() }))
}

fn admin_error_response(err: AdminError) -> Response {
    match err {
        AdminError::Conflict { current } => json_response(
            StatusCode::CONFLICT,
            json!({ "error": err.to_string(), "config_rev": current }),
        ),
        AdminError::Validation(msg) => json_error(StatusCode::UNPROCESSABLE_ENTITY, msg),
        AdminError::NotFound(msg) => json_error(StatusCode::NOT_FOUND, msg),
        AdminError::InvalidRequest(msg) => json_error(StatusCode::BAD_REQUEST, msg),
        AdminError::Io(msg) => json_error(StatusCode::INTERNAL_SERVER_ERROR, msg),
    }
}

fn parse_if_match(headers: &HeaderMap) -> Result<Option<u64>, String> {
    let Some(value) = headers.get(header::IF_MATCH) else {
        return Ok(None);
    };
    let raw = value
        .to_str()
        .map_err(|_| "invalid If-Match header".to_string())?
        .trim();
    if raw.is_empty() || raw == "*" {
        return Ok(None);
    }
    let raw = raw.trim_matches('"');
    raw.parse::<u64>()
        .map(Some)
        .map_err(|_| format!("invalid If-Match header {raw:?}"))
}

async fn get_status(State(state): State<Arc<AdminState>>) -> Response {
    json_response(StatusCode::OK, build_status(&state.manager))
}

async fn get_config(State(state): State<Arc<AdminState>>) -> Response {
    let (raw, api_state) = state.manager.raw_config();
    let Ok(config) = serde_json::from_slice::<Value>(&raw) else {
        return json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stored config is not valid JSON",
        );
    };
    json_response(
        StatusCode::OK,
        ConfigResponse {
            state: api_state,
            config,
        },
    )
}

async fn put_config(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    body: AxumBytes,
) -> Response {
    let if_match = match parse_if_match(&headers) {
        Ok(v) => v,
        Err(msg) => return json_error(StatusCode::BAD_REQUEST, msg),
    };
    match state.manager.replace_config(&body, if_match) {
        Ok(api_state) => json_response(StatusCode::OK, api_state),
        Err(err) => admin_error_response(err),
    }
}

async fn list_upstreams(State(state): State<Arc<AdminState>>) -> Response {
    let (raw, api_state) = state.manager.raw_config();
    let doc: Value = match serde_json::from_slice(&raw) {
        Ok(v) => v,
        Err(_) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "stored config is not valid JSON",
            )
        }
    };
    let servers = doc.get("servers").and_then(Value::as_object);
    let statuses: std::collections::HashMap<String, ServerStatus> =
        all_server_statuses(state.manager.registry())
            .into_iter()
            .map(|s| (s.name.clone(), s))
            .collect();
    let mut upstreams = Vec::new();
    for name in state.manager.registry().names() {
        let config = servers
            .and_then(|m| m.get(&name))
            .cloned()
            .unwrap_or(Value::Null);
        let status = statuses.get(&name).cloned().unwrap_or(ServerStatus {
            name: name.clone(),
            transport: String::new(),
            state: ServerState::Unknown,
            tools: 0,
            latency_ms: None,
            last_ok: None,
            last_error: None,
            retry_in_s: 0,
        });
        upstreams.push(UpstreamItem {
            name,
            config,
            status,
        });
    }
    json_response(
        StatusCode::OK,
        UpstreamListResponse {
            state: api_state,
            upstreams,
        },
    )
}

async fn put_upstream(
    State(state): State<Arc<AdminState>>,
    AxumPath(name): AxumPath<String>,
    headers: HeaderMap,
    body: AxumBytes,
) -> Response {
    let if_match = match parse_if_match(&headers) {
        Ok(v) => v,
        Err(msg) => return json_error(StatusCode::BAD_REQUEST, msg),
    };
    match state.manager.update_upstream(&name, &body, if_match) {
        Ok(api_state) => json_response(StatusCode::OK, api_state),
        Err(err) => admin_error_response(err),
    }
}

async fn delete_upstream(
    State(state): State<Arc<AdminState>>,
    AxumPath(name): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let if_match = match parse_if_match(&headers) {
        Ok(v) => v,
        Err(msg) => return json_error(StatusCode::BAD_REQUEST, msg),
    };
    match state.manager.delete_upstream(&name, if_match) {
        Ok(api_state) => json_response(StatusCode::OK, api_state),
        Err(err) => admin_error_response(err),
    }
}

async fn reload(State(state): State<Arc<AdminState>>) -> Response {
    match state.manager.reload() {
        Ok(api_state) => json_response(StatusCode::OK, api_state),
        Err(msg) => {
            let api_state = state.manager.state();
            let mut body = serde_json::to_value(api_state).unwrap_or_else(|_| json!({}));
            if let Some(obj) = body.as_object_mut() {
                obj.insert("error".into(), Value::String(msg));
            }
            json_response(StatusCode::UNPROCESSABLE_ENTITY, body)
        }
    }
}

async fn probe_upstream(
    State(state): State<Arc<AdminState>>,
    AxumPath(name): AxumPath<String>,
) -> Response {
    let registry = state.manager.registry();
    if !registry.has_server(&name) {
        return json_error(StatusCode::NOT_FOUND, format!("unknown server {name:?}"));
    }
    match registry.probe(&name).await {
        Ok(tools) => {
            let status = all_server_statuses(registry)
                .into_iter()
                .find(|s| s.name == name)
                .unwrap_or(ServerStatus {
                    name: name.clone(),
                    transport: String::new(),
                    state: ServerState::Unknown,
                    tools: tools.len() as u64,
                    latency_ms: None,
                    last_ok: None,
                    last_error: None,
                    retry_in_s: 0,
                });
            json_response(
                StatusCode::OK,
                ProbeResponse {
                    name,
                    tools: tools.len() as u64,
                    status,
                },
            )
        }
        Err(err) => json_error(StatusCode::BAD_GATEWAY, err.to_string()),
    }
}

async fn events(State(state): State<Arc<AdminState>>) -> Response {
    let mut rx = state.manager.subscribe();
    let (tx, body_rx) = mpsc::channel::<Result<AxumBytes, Infallible>>(16);
    tokio::spawn(async move {
        if tx
            .send(Ok(AxumBytes::from_static(b": connected\n\n")))
            .await
            .is_err()
        {
            return;
        }
        let mut ping = tokio::time::interval(Duration::from_secs(15));
        ping.tick().await;
        loop {
            tokio::select! {
                ev = rx.recv() => {
                    match ev {
                        Ok(event) => {
                            let kind = event.kind.clone();
                            let Ok(data) = serde_json::to_string(&event) else { continue };
                            let msg = format!("event: {kind}\ndata: {data}\n\n");
                            if tx.send(Ok(AxumBytes::from(msg))).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = ping.tick() => {
                    if tx.send(Ok(AxumBytes::from_static(b": ping\n\n"))).await.is_err() {
                        break;
                    }
                }
            }
        }
    });
    let stream = ReceiverStream::new(body_rx);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::CONNECTION, "keep-alive")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to build event stream",
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Upstream;
    use crate::registry::RegistryOptions;
    use std::sync::atomic::AtomicUsize;

    fn registry_for(cfg: &Config) -> Arc<Registry> {
        let dials = Arc::new(AtomicUsize::new(0));
        let dialer = Arc::new(move |_name: &str, _cfg: &Upstream| {
            dials.fetch_add(1, Ordering::SeqCst);
            let future = async { Err("not used".to_string()) };
            Box::pin(future) as crate::registry::DialFuture
        });
        Arc::new(Registry::new(cfg, RegistryOptions::new(dialer)))
    }

    fn temp_config(tag: &str, raw: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mcp-gateway-mgmt-{}-{}-{tag}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        std::fs::write(&path, raw).unwrap();
        path
    }

    fn minimal_raw(token: &str) -> String {
        format!(
            r#"{{
              "token": "{token}",
              "servers": {{"a": {{"transport": "http", "url": "http://127.0.0.1:9/mcp"}}}}
            }}"#
        )
    }

    fn new_manager(tag: &str, raw: &str) -> (Arc<ConfigManager>, PathBuf) {
        let path = temp_config(tag, raw);
        let cfg = config::parse(raw.as_bytes()).unwrap();
        let reg = registry_for(&cfg);
        let mgr = Arc::new(ConfigManager::new(
            path.clone(),
            cfg,
            raw.as_bytes().to_vec(),
            reg,
            ManagerOptions::default(),
        ));
        (mgr, path)
    }

    #[test]
    fn rfc3339_epoch_and_known_date() {
        assert_eq!(rfc3339(SystemTime::UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            rfc3339(UNIX_EPOCH + Duration::from_secs(1_797_667_637)),
            "2026-12-19T08:07:17Z"
        );
    }

    #[test]
    fn replace_and_upstream_crud_preserves_placeholders() {
        std::env::set_var("RS_MGMT_TOKEN_A", "expanded-secret");
        let raw = r#"{
          "token": "${RS_MGMT_TOKEN_A}",
          "idle_timeout": "60s",
          "servers": {"a": {"transport": "http", "url": "http://127.0.0.1:9/mcp"}}
        }"#;
        let (mgr, path) = new_manager("crud", raw);
        assert_eq!(mgr.state().config_rev, 1);
        let (raw_saved, _) = mgr.raw_config();
        assert!(String::from_utf8_lossy(&raw_saved).contains("${RS_MGMT_TOKEN_A}"));
        assert!(!String::from_utf8_lossy(&raw_saved).contains("expanded-secret"));
        assert_eq!(mgr.registry().names(), vec!["a"]);

        let st = mgr
            .update_upstream("b", br#"{"transport":"http","url":"http://127.0.0.1:10/mcp"}"#, None)
            .unwrap();
        assert_eq!(st.config_rev, 2);
        assert_eq!(mgr.registry().names(), vec!["a", "b"]);
        let disk = std::fs::read_to_string(&path).unwrap();
        assert!(disk.contains("\"b\"") && disk.contains("${RS_MGMT_TOKEN_A}"));
        assert!(!disk.contains("expanded-secret"));

        let err = mgr
            .update_upstream(
                "c",
                br#"{"transport":"http","url":"http://127.0.0.1:11/mcp"}"#,
                Some(1),
            )
            .unwrap_err();
        assert!(matches!(err, AdminError::Conflict { current: 2 }));

        let before = std::fs::read(&path).unwrap();
        let err = mgr
            .update_upstream("b", br#"{"transport":"bogus"}"#, None)
            .unwrap_err();
        assert!(matches!(err, AdminError::Validation(_)));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        assert_eq!(mgr.state().config_rev, 2);

        let st = mgr.delete_upstream("b", Some(2)).unwrap();
        assert_eq!(st.config_rev, 3);
        assert_eq!(mgr.registry().names(), vec!["a"]);
        assert!(matches!(
            mgr.delete_upstream("b", None).unwrap_err(),
            AdminError::NotFound(_)
        ));

        // Changing timeout fields sets restart_required.
        let raw2 = minimal_raw("mcp-token").replace("\"token\"", "\"idle_timeout\": \"90s\", \"token\"");
        let st = mgr.replace_config(raw2.as_bytes(), Some(3)).unwrap();
        assert_eq!(st.config_rev, 4);
        assert!(st.restart_required);
    }

    #[test]
    fn replace_file_preserves_existing_file_when_second_rename_fails() {
        let dir = temp_config("replace", &minimal_raw("t"));
        let dir = dir.parent().unwrap();
        let tmp = dir.join("new.tmp");
        let path = dir.join("target.json");
        let backup = dir.join("target.bak");
        std::fs::write(&tmp, b"new").unwrap();
        std::fs::write(&path, b"old").unwrap();

        let mut calls = 0;
        let err = replace_file_with(&tmp, &path, &backup, |from, to| {
            calls += 1;
            match calls {
                1 => Err(std::io::Error::new(std::io::ErrorKind::AlreadyExists, "exists")),
                2 => std::fs::rename(from, to),
                3 => Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "locked")),
                4 => std::fs::rename(from, to),
                _ => panic!("unexpected rename call"),
            }
        })
        .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert!(!backup.exists());

        std::fs::write(&tmp, b"new").unwrap();
        replace_file(&tmp, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        assert!(!tmp.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reload_reads_file_only_after_acquiring_lock() {
        let raw_a = minimal_raw("token-a");
        let (mgr, path) = new_manager("reload-lock", &raw_a);
        let guard = mgr.reload_lock.lock().unwrap();
        let mgr2 = Arc::clone(&mgr);
        let handle = std::thread::spawn(move || mgr2.reload());
        ::std::thread::sleep(Duration::from_millis(100));
        let raw_b = minimal_raw("token-b");
        std::fs::write(&path, &raw_b).unwrap();
        drop(guard);
        let state = handle.join().unwrap().unwrap();
        assert_eq!(state.config_rev, 2);
        let (saved, _) = mgr.raw_config();
        assert_eq!(String::from_utf8(saved).unwrap(), raw_b);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn router_auth_crud_conflicts_and_disabled() {
        use axum::body::Body;
        use http::{Method, Request};
        use tower::ServiceExt;

        std::env::set_var("RS_MGMT_ROUTER_TOKEN", "expanded-secret");
        let raw = r#"{
          "token": "${RS_MGMT_ROUTER_TOKEN}",
          "servers": {"a": {"transport": "http", "url": "http://127.0.0.1:9/mcp"}}
        }"#;
        let (mgr, path) = new_manager("router", raw);
        let app = router(Arc::clone(&mgr), "admin-secret");

        async fn call(
            app: &Router,
            method: Method,
            uri: &str,
            token: Option<&str>,
            if_match: Option<&str>,
            body: Option<Vec<u8>>,
        ) -> (StatusCode, Value) {
            let mut builder = Request::builder().method(method).uri(uri);
            if let Some(token) = token {
                builder = builder.header("Authorization", format!("Bearer {token}"));
            }
            if let Some(if_match) = if_match {
                builder = builder.header("If-Match", if_match);
            }
            let req = builder
                .body(Body::from(body.unwrap_or_default()))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), 2 << 20)
                .await
                .unwrap();
            let value = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap_or(Value::Null)
            };
            (status, value)
        }

        let (status, _) = call(&app, Method::GET, "/api/v1/status", None, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = call(
            &app,
            Method::GET,
            "/api/v1/status",
            Some("wrong"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body) = call(
            &app,
            Method::GET,
            "/api/v1/status",
            Some("admin-secret"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["config_rev"], 1);
        assert!(body["reload_error"].is_null());

        let (status, body) = call(
            &app,
            Method::GET,
            "/api/v1/config",
            Some("admin-secret"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let raw = body["config"].to_string();
        assert!(raw.contains("${RS_MGMT_ROUTER_TOKEN}") && !raw.contains("expanded-secret"));

        let (status, body) = call(
            &app,
            Method::PUT,
            "/api/v1/upstreams/b",
            Some("admin-secret"),
            Some("1"),
            Some(br#"{"transport":"http","url":"http://127.0.0.1:10/mcp"}"#.to_vec()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["config_rev"], 2);

        let (status, body) = call(
            &app,
            Method::PUT,
            "/api/v1/upstreams/c",
            Some("admin-secret"),
            Some("1"),
            Some(br#"{"transport":"http","url":"http://127.0.0.1:11/mcp"}"#.to_vec()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["config_rev"], 2);

        let (status, _) = call(
            &app,
            Method::PUT,
            "/api/v1/upstreams/bad",
            Some("admin-secret"),
            None,
            Some(br#"{"transport":"bogus"}"#.to_vec()),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let (status, body) = call(
            &app,
            Method::GET,
            "/api/v1/upstreams",
            Some("admin-secret"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let names: Vec<&str> = body["upstreams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|u| u["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["a", "b"]);

        let (status, _) = call(
            &app,
            Method::DELETE,
            "/api/v1/upstreams/b",
            Some("admin-secret"),
            Some("2"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(mgr.state().config_rev, 3);
        assert_eq!(mgr.registry().names(), vec!["a"]);
        assert!(std::fs::read_to_string(&path).unwrap().contains("${RS_MGMT_ROUTER_TOKEN}"));

        let (status, _) = call(
            &app,
            Method::PUT,
            "/api/v1/upstreams/x",
            Some("admin-secret"),
            Some("stale"),
            Some(b"{}".to_vec()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let disabled = router(mgr, "");
        let (status, _) = call(&disabled, Method::GET, "/api/v1/status", None, None, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn watcher_reloads_valid_and_keeps_old_on_error() {
        let raw = minimal_raw("mcp-token");
        let path = temp_config("watch", &raw);
        let cfg = config::parse(raw.as_bytes()).unwrap();
        let reg = registry_for(&cfg);
        let opts = ManagerOptions {
            watch_interval: Duration::from_millis(10),
        };
        let mgr = Arc::new(ConfigManager::new(
            path.clone(),
            cfg,
            raw.as_bytes().to_vec(),
            reg,
            opts,
        ));
        let mut events = mgr.subscribe();
        let ct = CancellationToken::new();
        mgr.start(ct.clone());

        let v2 = raw.replace(
            r#""servers": {"a": {"transport": "http", "url": "http://127.0.0.1:9/mcp"}}"#,
            r#""servers": {"a": {"transport": "http", "url": "http://127.0.0.1:9/mcp"}, "b": {"transport": "http", "url": "http://127.0.0.1:10/mcp"}}"#,
        );
        std::fs::write(&path, v2).unwrap();
        let mut reloaded = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(ev) = tokio::time::timeout(Duration::from_millis(100), events.recv()).await {
                if let Ok(ev) = ev {
                    if ev.kind == "config.reloaded" && ev.config_rev >= 2 {
                        reloaded = true;
                        break;
                    }
                }
            }
        }
        assert!(reloaded, "watcher did not reload");
        assert_eq!(mgr.registry().names(), vec!["a", "b"]);

        std::fs::write(&path, r#"{"servers":{"a":{"transport":"bogus"}}}"#).unwrap();
        let mut failed = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(100), events.recv()).await {
                if ev.kind == "config.reload_failed" {
                    failed = true;
                    break;
                }
            }
        }
        assert!(failed, "watcher did not emit reload_failed");
        let st = mgr.state();
        assert!(st.reload_error.is_some());
        assert_eq!(st.config_rev, 2);
        assert_eq!(mgr.registry().names(), vec!["a", "b"]);

        std::fs::write(&path, raw).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if mgr.state().reload_error.is_none() && mgr.state().config_rev == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let st = mgr.state();
        assert!(st.reload_error.is_none() && st.config_rev == 3);
        ct.cancel();
    }
}
