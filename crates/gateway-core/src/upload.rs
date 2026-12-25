//! Gateway-local upload staging and lazy per-upstream resolution.
//!
//! `/upload/<server>` stores bytes in the gateway cache without contacting the
//! upstream. `call_tool` resolves `$gateway_upload` placeholders (and bare
//! `gwup_...` ids) according to the upstream's explicit `upload.mode`.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::{pin, Pin};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{Extension, Path as AxumPath, Query};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;
use url::Url;
use uuid::Uuid;

use crate::config::{Upstream, UploadPolicy};
use crate::mgmt::rfc3339;
use crate::registry::Registry;

pub const PLACEHOLDER_KEY: &str = "$gateway_upload";
const ID_PREFIX: &str = "gwup_";
const ID_HEX_LEN: usize = 24;
const CLEANUP_EVERY: Duration = Duration::from_secs(60);
const DEFAULT_TTL: Duration = Duration::from_secs(15 * 60);
const ORPHAN_GRACE: Duration = Duration::from_secs(5 * 60);
const TEMP_GRACE: Duration = Duration::from_secs(60 * 60);
const MAX_FILENAME_CHARS: usize = 255;

#[derive(Debug, thiserror::Error)]
pub enum UploadError {
    #[error("file exceeds the gateway upload limit")]
    TooLarge,
    #[error("upload not found")]
    NotFound,
    #[error("upload expired")]
    Expired,
    #[error("filename is required")]
    MissingFilename,
    #[error("invalid filename")]
    InvalidFilename,
    #[error("reading upload body: {0}")]
    Body(String),
    #[error("upload storage: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedUpload {
    pub id: String,
    pub filename: String,
    pub size: u64,
    pub expires_at: String,
}

#[derive(Serialize, Deserialize)]
struct StoredMeta {
    id: String,
    filename: String,
    size: u64,
    expires_unix_ms: u64,
}

/// Platform user cache directory for gateway uploads.
pub fn default_dir() -> Result<PathBuf, String> {
    crate::paths::upload_dir()
}

pub struct Store {
    dir: PathBuf,
    ttl: Duration,
    now: Arc<dyn Fn() -> SystemTime + Send + Sync>,
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>, ttl: Duration) -> Self {
        Self {
            dir: dir.into(),
            ttl: if ttl.is_zero() { DEFAULT_TTL } else { ttl },
            now: Arc::new(SystemTime::now),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn data_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.bin"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn now_ms(&self) -> u64 {
        unix_ms((self.now)())
    }

    pub fn start(self: &Arc<Self>, ct: CancellationToken) {
        let store = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(CLEANUP_EVERY);
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ct.cancelled() => break,
                    _ = ticker.tick() => store.cleanup().await,
                }
            }
        });
    }

    pub async fn save_body(
        &self,
        filename: &str,
        body: Body,
        max_bytes: u64,
    ) -> Result<StagedUpload, UploadError> {
        let filename = filename.trim();
        if filename.is_empty() {
            return Err(UploadError::MissingFilename);
        }
        if !valid_filename(filename) {
            return Err(UploadError::InvalidFilename);
        }
        tokio::fs::create_dir_all(&self.dir).await?;
        set_private_dir(&self.dir)?;

        let id = new_id();
        let tmp = self.dir.join(format!(".upload-{id}.tmp"));
        let data_path = self.data_path(&id);
        let mut file = tokio::fs::File::create(&tmp).await?;
        let mut stream = pin!(body.into_data_stream());
        let mut size = 0u64;
        while let Some(chunk) = stream.next().await {
            let chunk: Bytes = match chunk {
                Ok(chunk) => chunk,
                Err(err) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return Err(UploadError::Body(err.to_string()));
                }
            };
            size = size.saturating_add(chunk.len() as u64);
            if size > max_bytes {
                drop(file);
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(UploadError::TooLarge);
            }
            if let Err(err) = file.write_all(&chunk).await {
                drop(file);
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(err.into());
            }
        }
        if let Err(err) = file.sync_all().await {
            drop(file);
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(err.into());
        }
        drop(file);
        if let Err(err) = set_private_file(&tmp) {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(err.into());
        }
        if let Err(err) = tokio::fs::rename(&tmp, &data_path).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(err.into());
        }

        let expires_unix_ms = self
            .now_ms()
            .saturating_add(self.ttl.as_millis() as u64);
        let meta = StoredMeta {
            id: id.clone(),
            filename: filename.to_string(),
            size,
            expires_unix_ms,
        };
        let meta_bytes = match serde_json::to_vec(&meta) {
            Ok(bytes) => bytes,
            Err(err) => {
                let _ = tokio::fs::remove_file(&data_path).await;
                return Err(UploadError::Body(err.to_string()));
            }
        };
        let meta_tmp = self.dir.join(format!(".meta-{id}.tmp"));
        let meta_path = self.meta_path(&id);
        let result = async {
            let mut file = tokio::fs::File::create(&meta_tmp).await?;
            file.write_all(&meta_bytes).await?;
            file.sync_all().await?;
            drop(file);
            set_private_file(&meta_tmp)?;
            tokio::fs::rename(&meta_tmp, &meta_path).await
        }
        .await;
        if let Err(err) = result {
            let _ = tokio::fs::remove_file(&meta_tmp).await;
            let _ = tokio::fs::remove_file(&data_path).await;
            return Err(err.into());
        }

        Ok(StagedUpload {
            id,
            filename: filename.to_string(),
            size,
            expires_at: rfc3339(UNIX_EPOCH + Duration::from_millis(expires_unix_ms)),
        })
    }

    pub async fn lookup(&self, id: &str) -> Result<StagedUpload, UploadError> {
        if !valid_id(id) {
            return Err(UploadError::NotFound);
        }
        let meta_path = self.meta_path(id);
        let raw = match tokio::fs::read(&meta_path).await {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(UploadError::NotFound)
            }
            Err(err) => return Err(err.into()),
        };
        let meta: StoredMeta =
            serde_json::from_slice(&raw).map_err(|_| UploadError::NotFound)?;
        if tokio::fs::metadata(self.data_path(id)).await.is_err() {
            return Err(UploadError::NotFound);
        }
        if self.now_ms() >= meta.expires_unix_ms {
            let _ = tokio::fs::remove_file(&meta_path).await;
            let _ = tokio::fs::remove_file(self.data_path(id)).await;
            return Err(UploadError::Expired);
        }
        Ok(StagedUpload {
            id: meta.id,
            filename: meta.filename,
            size: meta.size,
            expires_at: rfc3339(UNIX_EPOCH + Duration::from_millis(meta.expires_unix_ms)),
        })
    }

    pub async fn read(&self, id: &str) -> Result<(StagedUpload, Vec<u8>), UploadError> {
        let staged = self.lookup(id).await?;
        let data = match tokio::fs::read(self.data_path(id)).await {
            Ok(data) => data,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(UploadError::NotFound)
            }
            Err(err) => return Err(err.into()),
        };
        Ok((staged, data))
    }

    pub async fn cleanup(&self) {
        let Ok(mut entries) = tokio::fs::read_dir(&self.dir).await else {
            return;
        };
        let now_time = (self.now)();
        let now = unix_ms(now_time);
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                if name.starts_with(".upload-") || name.starts_with(".meta-") {
                    let old_enough = entry
                        .metadata()
                        .await
                        .ok()
                        .and_then(|meta| meta.modified().ok())
                        .map(|modified| {
                            now_time
                                .duration_since(modified)
                                .unwrap_or_default()
                                >= TEMP_GRACE
                        })
                        .unwrap_or(false);
                    if old_enough {
                        let _ = tokio::fs::remove_file(entry.path()).await;
                    }
                }
                continue;
            }
            if let Some(id) = name.strip_suffix(".json") {
                let expired = match tokio::fs::read(entry.path()).await {
                    Ok(raw) => match serde_json::from_slice::<StoredMeta>(&raw) {
                        Ok(meta) => now >= meta.expires_unix_ms,
                        Err(_) => true,
                    },
                    Err(_) => false,
                };
                if expired {
                    let _ = tokio::fs::remove_file(entry.path()).await;
                    let _ = tokio::fs::remove_file(self.data_path(id)).await;
                }
            } else if let Some(id) = name.strip_suffix(".bin") {
                if tokio::fs::metadata(self.meta_path(id)).await.is_err() {
                    let old_enough = entry
                        .metadata()
                        .await
                        .ok()
                        .and_then(|meta| meta.modified().ok())
                        .map(|modified| {
                            now_time
                                .duration_since(modified)
                                .unwrap_or_default()
                                >= ORPHAN_GRACE
                        })
                        .unwrap_or(false);
                    if old_enough {
                        let _ = tokio::fs::remove_file(entry.path()).await;
                    }
                }
            }
        }
    }
}

fn valid_filename(filename: &str) -> bool {
    filename.chars().count() <= MAX_FILENAME_CHARS
        && !filename
            .chars()
            .any(|c| c.is_control() || c == '/' || c == '\\')
}

fn new_id() -> String {
    let uuid = Uuid::new_v4().simple().to_string();
    format!("{ID_PREFIX}{}", &uuid[..ID_HEX_LEN])
}

fn valid_id(id: &str) -> bool {
    let Some(rest) = id.strip_prefix(ID_PREFIX) else {
        return false;
    };
    rest.len() == ID_HEX_LEN && rest.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(unix)]
fn set_private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_private_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_private_file(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_private_file(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

pub struct UploadResolver {
    store: Arc<Store>,
    registry: Arc<Registry>,
    client: reqwest::Client,
}

impl UploadResolver {
    pub fn new(store: Arc<Store>, registry: Arc<Registry>) -> Result<Self, String> {
        crate::install_crypto_provider();
        let client = reqwest::Client::builder()
            .timeout(registry.call_timeout())
            .build()
            .map_err(|err| format!("build upload HTTP client: {err}"))?;
        Ok(Self {
            store,
            registry,
            client,
        })
    }

    pub async fn resolve_arguments(
        &self,
        server: &str,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, String> {
        let timeout = self.registry.call_timeout();
        match tokio::time::timeout(timeout, self.resolve_arguments_inner(server, args)).await {
            Ok(result) => result,
            Err(_) => Err(format!(
                "upload resolution timed out after {} ms",
                timeout.as_millis()
            )),
        }
    }

    async fn resolve_arguments_inner(
        &self,
        server: &str,
        args: &Map<String, Value>,
    ) -> Result<Map<String, Value>, String> {
        let mut out = Map::with_capacity(args.len());
        for (key, value) in args {
            out.insert(key.clone(), self.resolve_value(server, value).await?);
        }
        Ok(out)
    }

    fn resolve_value<'a>(
        &'a self,
        server: &'a str,
        value: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'a>> {
        Box::pin(async move {
            match value {
                Value::Object(map) => {
                    if map.len() == 1 {
                        if let Some(raw) = map.get(PLACEHOLDER_KEY) {
                            let id = raw
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| {
                                    format!("{PLACEHOLDER_KEY} must be a non-empty upload id")
                                })?;
                            return self.resolve_id(server, id).await;
                        }
                    }
                    let mut out = Map::with_capacity(map.len());
                    for (key, item) in map {
                        out.insert(key.clone(), self.resolve_value(server, item).await?);
                    }
                    Ok(Value::Object(out))
                }
                Value::Array(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        out.push(self.resolve_value(server, item).await?);
                    }
                    Ok(Value::Array(out))
                }
                Value::String(s) if s.starts_with(ID_PREFIX) => {
                    self.resolve_id(server, s).await
                }
                other => Ok(other.clone()),
            }
        })
    }

    async fn resolve_id(&self, server: &str, id: &str) -> Result<Value, String> {
        let staged = self.store.lookup(id).await.map_err(|err| match err {
            UploadError::Expired => {
                format!("upload {id} has expired; upload the file again")
            }
            UploadError::NotFound => {
                format!("upload {id} was not found; upload the file again")
            }
            other => format!("upload {id}: {other}"),
        })?;
        let upstream = self
            .registry
            .upstream(server)
            .ok_or_else(|| format!("unknown server {server:?}"))?;
        let Some(policy) = upstream.upload.as_ref() else {
            return Err(format!("server {server:?} has no upload mode configured"));
        };
        match policy.mode.as_str() {
            "http_upload" => {
                self.http_upload(server, &upstream, policy, &staged).await
            }
            "inline_base64" => {
                let (_, data) = self
                    .store
                    .read(id)
                    .await
                    .map_err(|err| format!("upload {id}: {err}"))?;
                Ok(Value::String(
                    base64::engine::general_purpose::STANDARD.encode(data),
                ))
            }
            "inline_text" => {
                let (_, data) = self
                    .store
                    .read(id)
                    .await
                    .map_err(|err| format!("upload {id}: {err}"))?;
                let text = String::from_utf8(data)
                    .map_err(|_| format!("upload {id} is not valid UTF-8 for inline_text"))?;
                Ok(Value::String(text))
            }
            "local_path" => {
                let path = std::fs::canonicalize(self.store.data_path(id))
                    .map_err(|err| format!("upload {id} path: {err}"))?;
                Ok(Value::String(path.to_string_lossy().into_owned()))
            }
            other => Err(format!(
                "server {server:?} has unsupported upload mode {other:?}"
            )),
        }
    }

    async fn http_upload(
        &self,
        server: &str,
        upstream: &Upstream,
        policy: &UploadPolicy,
        staged: &StagedUpload,
    ) -> Result<Value, String> {
        if policy.url.is_empty() {
            return Err(format!(
                "server {server:?} http_upload requires upload.url"
            ));
        }
        let mut url =
            Url::parse(&policy.url).map_err(|err| format!("server {server:?} invalid upload.url: {err}"))?;
        url.query_pairs_mut().append_pair("filename", &staged.filename);
        let bytes = tokio::fs::read(self.store.data_path(&staged.id))
            .await
            .map_err(|err| format!("upload {}: {err}", staged.id))?;
        let mut request = self
            .client
            .post(url)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::ACCEPT, "application/json")
            .body(bytes);
        for (key, value) in &upstream.headers {
            request = request.header(key, value);
        }
        let mut response = request.send().await.map_err(|err| {
            if err.is_timeout() {
                format!("upstream {server:?} upload timed out")
            } else {
                format!("upstream {server:?} upload: {err}")
            }
        })?;
        let status = response.status();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|err| format!("upstream {server:?} upload response: {err}"))?
        {
            body.extend_from_slice(&chunk);
            if body.len() > 1 << 20 {
                return Err(format!("upstream {server:?} upload: response too large"));
            }
        }
        let text = String::from_utf8_lossy(&body).trim().to_string();
        if !status.is_success() {
            return Err(format!(
                "upstream {server:?} upload: HTTP {}: {}",
                status.as_u16(),
                truncate(&text, 300)
            ));
        }
        let payload: Value = serde_json::from_slice(&body)
            .map_err(|_| format!("upstream {server:?} upload: response has no id: {}", truncate(&text, 200)))?;
        payload
            .get("id")
            .filter(|id| !id.is_null())
            .cloned()
            .ok_or_else(|| format!("upstream {server:?} upload: response has no id: {}", truncate(&text, 200)))
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[derive(Clone)]
pub struct UploadHttpState {
    pub store: Arc<Store>,
    pub registry: Arc<Registry>,
    pub max_upload: u64,
}

#[derive(Debug, Deserialize)]
pub struct UploadQuery {
    pub filename: Option<String>,
}

fn upload_error_response(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({ "error": message.into() })),
    )
        .into_response()
}

/// `POST /upload/<server>?filename=<name>` — stores locally, no upstream contact.
pub async fn upload_handler(
    Extension(state): Extension<Arc<UploadHttpState>>,
    AxumPath(server): AxumPath<String>,
    Query(query): Query<UploadQuery>,
    body: Body,
) -> Response {
    let Some(upstream) = state.registry.upstream(&server) else {
        return upload_error_response(
            StatusCode::BAD_REQUEST,
            format!("unknown server {server:?}"),
        );
    };
    if upstream.upload.is_none() {
        return upload_error_response(
            StatusCode::BAD_REQUEST,
            format!("server {server:?} does not support uploads (set upload.mode)"),
        );
    }
    let requires = upstream.upload_requires_any();
    if !requires
        .iter()
        .any(|tool| state.registry.allowed(&server, tool))
    {
        return upload_error_response(
            StatusCode::FORBIDDEN,
            format!(
                "server {server:?} allows none of {}, so uploads are disabled for it",
                requires.join(", ")
            ),
        );
    }
    let Some(filename) = query.filename else {
        return upload_error_response(StatusCode::BAD_REQUEST, "filename is required");
    };
    if filename.trim().is_empty() {
        return upload_error_response(StatusCode::BAD_REQUEST, "filename is required");
    }
    match state
        .store
        .save_body(&filename, body, state.max_upload)
        .await
    {
        Ok(staged) => {
            let mut response = Json(staged).into_response();
            *response.status_mut() = StatusCode::CREATED;
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(UploadError::TooLarge) => {
            upload_error_response(StatusCode::PAYLOAD_TOO_LARGE, UploadError::TooLarge.to_string())
        }
        Err(UploadError::MissingFilename) | Err(UploadError::InvalidFilename) => {
            upload_error_response(StatusCode::BAD_REQUEST, format!("invalid filename {filename:?}"))
        }
        Err(UploadError::Body(msg)) => upload_error_response(StatusCode::BAD_REQUEST, msg),
        Err(err) => upload_error_response(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    use axum::routing::post;
    use axum::Router;
    use tokio::net::TcpListener;
    use tower::ServiceExt;

    use crate::config::{Config, Upstream};
    use crate::registry::{DialFuture, Dialer, RegistryOptions};

    #[derive(Clone)]
    struct TestClock(Arc<Mutex<SystemTime>>);

    impl TestClock {
        fn new() -> Self {
            Self(Arc::new(Mutex::new(UNIX_EPOCH + Duration::from_secs(1_800_000_000))))
        }
        fn now(&self) -> SystemTime {
            *self.0.lock().unwrap()
        }
        fn advance(&self, d: Duration) {
            *self.0.lock().unwrap() += d;
        }
    }

    fn test_store(tag: &str, clock: &TestClock) -> Arc<Store> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "mcp-gateway-upload-{}-{}-{tag}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = Store::new(&dir, Duration::from_secs(900));
        let c = clock.clone();
        store.now = Arc::new(move || c.now());
        Arc::new(store)
    }

    fn registry_with(upstream: Upstream) -> Arc<Registry> {
        let mut cfg: Config = serde_json::from_str(r#"{"servers":{}}"#).unwrap();
        cfg.servers.insert("up".into(), upstream);
        let dialer: Dialer = Arc::new(|_name: &str, _cfg: &Upstream| {
            let fut = async { Err("unused".to_string()) };
            Box::pin(fut) as DialFuture
        });
        Arc::new(Registry::new(&cfg, RegistryOptions::new(dialer)))
    }

    fn registry_with_timeout(upstream: Upstream, call_timeout: Duration) -> Arc<Registry> {
        let mut cfg: Config = serde_json::from_str(r#"{"servers":{}}"#).unwrap();
        cfg.servers.insert("up".into(), upstream);
        let dialer: Dialer = Arc::new(|_name: &str, _cfg: &Upstream| {
            let fut = async { Err("unused".to_string()) };
            Box::pin(fut) as DialFuture
        });
        let mut opts = RegistryOptions::new(dialer);
        opts.call_timeout = call_timeout;
        Arc::new(Registry::new(&cfg, opts))
    }

    fn upstream_with(policy: UploadPolicy) -> Upstream {
        Upstream {
            transport: "stdio".into(),
            url: String::new(),
            upload: Some(policy),
            headers: Default::default(),
            command: vec!["/bin/true".into()],
            env: Default::default(),
            cwd: String::new(),
            allow: vec![],
            deny: vec![],
            idle_timeout: None,
            upload_requires_any: None,
        }
    }

    #[tokio::test]
    async fn store_saves_locally_enforces_size_and_expires() {
        let clock = TestClock::new();
        let store = test_store("store", &clock);
        let staged = store
            .save_body("report.bin", Body::from("hello"), 5)
            .await
            .unwrap();
        assert!(valid_id(&staged.id));
        assert_eq!(staged.filename, "report.bin");
        assert_eq!(staged.size, 5);
        assert_eq!(std::fs::read(store.data_path(&staged.id)).unwrap(), b"hello");
        assert!(store.lookup(&staged.id).await.is_ok());

        let err = store
            .save_body("big.bin", Body::from("123456"), 5)
            .await
            .unwrap_err();
        assert!(matches!(err, UploadError::TooLarge));
        assert!(matches!(
            store.save_body("", Body::from("x"), 5).await.unwrap_err(),
            UploadError::MissingFilename
        ));
        assert!(matches!(
            store
                .save_body("../x", Body::from("x"), 5)
                .await
                .unwrap_err(),
            UploadError::InvalidFilename
        ));

        clock.advance(Duration::from_secs(900));
        assert!(matches!(
            store.lookup(&staged.id).await.unwrap_err(),
            UploadError::Expired
        ));
        assert!(!store.data_path(&staged.id).exists());

        let first = store
            .save_body("a.txt", Body::from("a"), 5)
            .await
            .unwrap();
        let second = store
            .save_body("b.txt", Body::from("b"), 5)
            .await
            .unwrap();
        clock.advance(Duration::from_secs(901));
        store.cleanup().await;
        assert!(!store.data_path(&first.id).exists());
        assert!(!store.meta_path(&second.id).exists());
    }

    fn set_mtime(path: &Path, time: SystemTime) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_times(std::fs::FileTimes::new().set_modified(time))
            .unwrap();
    }

    #[tokio::test]
    async fn cleanup_only_removes_old_orphan_data_files() {
        let clock = TestClock::new();
        let store = test_store("orphan", &clock);
        tokio::fs::create_dir_all(store.dir()).await.unwrap();
        let fresh = store.data_path("gwup_000000000000000000000001");
        let old = store.data_path("gwup_000000000000000000000002");
        std::fs::write(&fresh, b"fresh").unwrap();
        std::fs::write(&old, b"old").unwrap();
        set_mtime(&fresh, clock.now());
        set_mtime(&old, clock.now() - Duration::from_secs(301));

        store.cleanup().await;
        assert!(fresh.exists(), "fresh orphan must survive cleanup race");
        assert!(!old.exists(), "stale orphan should be removed");
    }

    #[tokio::test]
    async fn cleanup_removes_only_stale_upload_temp_files() {
        let clock = TestClock::new();
        let store = test_store("temps", &clock);
        tokio::fs::create_dir_all(store.dir()).await.unwrap();
        let old_tmp = store.dir().join(".upload-old.tmp");
        let fresh_tmp = store.dir().join(".meta-fresh.tmp");
        std::fs::write(&old_tmp, b"old").unwrap();
        std::fs::write(&fresh_tmp, b"fresh").unwrap();
        set_mtime(&old_tmp, clock.now() - Duration::from_secs(3601));
        set_mtime(&fresh_tmp, clock.now());

        store.cleanup().await;
        assert!(!old_tmp.exists(), "stale temp file should be removed");
        assert!(fresh_tmp.exists(), "fresh temp file must survive");
    }

    #[tokio::test]
    async fn resolver_handles_inline_and_local_modes() {
        let clock = TestClock::new();
        let store = test_store("inline", &clock);
        let staged = store
            .save_body("a.txt", Body::from("héllo"), 100)
            .await
            .unwrap();

        for (mode, want) in [
            ("inline_base64", "aMOpbGxv"),
            ("inline_text", "héllo"),
        ] {
            let reg = registry_with(upstream_with(UploadPolicy {
                mode: mode.into(),
                url: String::new(),
            }));
            let resolver = UploadResolver::new(Arc::clone(&store), reg).unwrap();
            let args = json!({
                "file": {PLACEHOLDER_KEY: staged.id},
                "copy": staged.id,
                "nested": [staged.id, "plain", 3],
                "n": 7
            });
            let map = args.as_object().unwrap();
            let resolved = resolver.resolve_arguments("up", map).await.unwrap();
            assert_eq!(resolved["file"], want);
            assert_eq!(resolved["copy"], want);
            assert_eq!(resolved["nested"], json!([want, "plain", 3]));
            assert_eq!(resolved["n"], 7);
            assert_eq!(map["copy"], staged.id);
        }

        let reg = registry_with(upstream_with(UploadPolicy {
            mode: "local_path".into(),
            url: String::new(),
        }));
        let resolver = UploadResolver::new(Arc::clone(&store), reg).unwrap();
        let resolved = resolver
            .resolve_arguments(
                "up",
                json!({"file": {PLACEHOLDER_KEY: staged.id}})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        let path = resolved["file"].as_str().unwrap();
        assert!(Path::new(path).is_absolute());
        assert_eq!(std::fs::read(path).unwrap(), "héllo".as_bytes());

        let mismatch = registry_with(upstream_with(UploadPolicy {
            mode: "inline_base64".into(),
            url: String::new(),
        }));
        let resolver = UploadResolver::new(Arc::clone(&store), mismatch).unwrap();
        assert!(resolver
            .resolve_arguments(
                "up",
                json!({"file": {PLACEHOLDER_KEY: 42}})
                    .as_object()
                    .unwrap(),
            )
            .await
            .is_err());
        assert!(resolver
            .resolve_arguments("up", json!({"x": "gwup_missing"}).as_object().unwrap())
            .await
            .unwrap_err()
            .contains("not found"));
        clock.advance(Duration::from_secs(901));
        assert!(resolver
            .resolve_arguments("up", json!({"x": staged.id}).as_object().unwrap())
            .await
            .unwrap_err()
            .contains("expired"));
    }

    #[tokio::test]
    async fn resolver_http_upload_is_lazy_and_preserves_query_and_headers() {
        #[derive(Clone)]
        struct Seen(Arc<Mutex<Vec<(String, String, String, Vec<u8>)>>>);
        async fn handler(
            axum::extract::State(seen): axum::extract::State<Seen>,
            axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
            headers: axum::http::HeaderMap,
            body: Bytes,
        ) -> Json<Value> {
            seen.0.lock().unwrap().push((
                uri.to_string(),
                headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string(),
                headers
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string(),
                body.to_vec(),
            ));
            Json(json!({"id":"up-42"}))
        }

        let seen = Seen(Arc::new(Mutex::new(Vec::new())));
        let app = Router::new()
            .route("/upload", post(handler))
            .with_state(seen.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let clock = TestClock::new();
        let store = test_store("http", &clock);
        let staged = store
            .save_body("report.pdf", Body::from("pdf-bytes"), 100)
            .await
            .unwrap();
        let mut up = upstream_with(UploadPolicy {
            mode: "http_upload".into(),
            url: format!("http://{addr}/upload?tenant=a"),
        });
        up.headers
            .insert("Authorization".into(), "Bearer upstream-token".into());
        let reg = registry_with(up);
        let resolver = UploadResolver::new(Arc::clone(&store), reg).unwrap();
        assert!(seen.0.lock().unwrap().is_empty());

        let resolved = resolver
            .resolve_arguments(
                "up",
                json!({"file": {PLACEHOLDER_KEY: staged.id}, "copy": staged.id})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resolved["file"], "up-42");
        assert_eq!(resolved["copy"], "up-42");
        let seen = seen.0.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        for (uri, auth, ctype, body) in seen {
            assert!(uri.contains("/upload?"), "uri: {uri}");
            assert!(uri.contains("tenant=a") && uri.contains("filename=report.pdf"));
            assert_eq!(auth, "Bearer upstream-token");
            assert_eq!(ctype, "application/octet-stream");
            assert_eq!(body, b"pdf-bytes");
        }
        handle.abort();
    }

    #[tokio::test]
    async fn http_upload_is_bounded_by_call_timeout() {
        async fn slow() -> Json<Value> {
            tokio::time::sleep(Duration::from_secs(2)).await;
            Json(json!({"id": "late"}))
        }

        let app = Router::new().route("/upload", post(slow));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let clock = TestClock::new();
        let store = test_store("timeout", &clock);
        let staged = store
            .save_body("slow.txt", Body::from("slow"), 100)
            .await
            .unwrap();
        let up = upstream_with(UploadPolicy {
            mode: "http_upload".into(),
            url: format!("http://{addr}/upload"),
        });
        let reg = registry_with_timeout(up, Duration::from_millis(200));
        let resolver = UploadResolver::new(Arc::clone(&store), reg).unwrap();
        let start = std::time::Instant::now();
        let err = resolver
            .resolve_arguments(
                "up",
                json!({"file": {PLACEHOLDER_KEY: staged.id}})
                    .as_object()
                    .unwrap(),
            )
            .await
            .unwrap_err();
        assert!(err.to_lowercase().contains("timed out"), "err: {err}");
        assert!(start.elapsed() < Duration::from_secs(1));
        handle.abort();
    }

    #[tokio::test]
    async fn upload_handler_validates_policy_gate_and_size() {
        let clock = TestClock::new();
        let store = test_store("handler", &clock);
        let reg = registry_with(Upstream {
            transport: "stdio".into(),
            url: String::new(),
            upload: Some(UploadPolicy {
                mode: "inline_base64".into(),
                url: String::new(),
            }),
            headers: Default::default(),
            command: vec!["/bin/true".into()],
            env: Default::default(),
            cwd: String::new(),
            allow: vec!["echo".into()],
            deny: vec!["echo".into()],
            idle_timeout: None,
            upload_requires_any: Some(vec!["echo".into()]),
        });
        let state = Arc::new(UploadHttpState {
            store: Arc::clone(&store),
            registry: Arc::clone(&reg),
            max_upload: 4,
        });

        // Denied upload policy gate.
        let app = Router::new()
            .route("/upload/{server}", post(upload_handler))
            .layer(Extension(state.clone()));
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/upload/up?filename=x.txt")
            .body(Body::from("data"))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        // Replace registry with allowed echo and test success/size/unknown.
        let mut allowed = Upstream {
            transport: "stdio".into(),
            url: String::new(),
            upload: Some(UploadPolicy {
                mode: "inline_base64".into(),
                url: String::new(),
            }),
            headers: Default::default(),
            command: vec!["/bin/true".into()],
            env: Default::default(),
            cwd: String::new(),
            allow: vec!["echo".into()],
            deny: vec![],
            idle_timeout: None,
            upload_requires_any: Some(vec!["echo".into()]),
        };
        allowed.allow = vec!["echo".into()];
        let ok_reg = registry_with(allowed);
        let app = Router::new()
            .route("/upload/{server}", post(upload_handler))
            .layer(Extension(Arc::new(UploadHttpState {
                store,
                registry: ok_reg,
                max_upload: 4,
            })));
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/upload/up?filename=a.txt")
            .body(Body::from("12345"))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/upload/up?filename=a.txt")
            .body(Body::from("data"))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body["id"].as_str().unwrap().starts_with("gwup_"));
        assert_eq!(body["size"], 4);

        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/upload/nope?filename=a.txt")
            .body(Body::from("data"))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}
