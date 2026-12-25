//! Upstream connection registry: lazy connect, single-flight, failure backoff,
//! idle close and hot-reload reconciliation.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use rmcp::model::{CallToolResult, JsonObject, Tool};
use tokio::sync::watch;

use crate::config::{Config, Upstream};

const BACKOFF_INITIAL: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// The slice of a connected upstream session the registry owns.
#[async_trait]
pub trait Session: Send + Sync {
    async fn list_tools(&self, max_pages: usize) -> Result<Vec<Tool>, String>;
    async fn call_tool(
        &self,
        name: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, String>;
    async fn close(&self) -> Result<(), String>;
}

pub type DialFuture =
    Pin<Box<dyn Future<Output = Result<Arc<dyn Session>, String>> + Send + 'static>>;
pub type Dialer = Arc<dyn Fn(&str, &Upstream) -> DialFuture + Send + Sync>;

#[derive(Debug, thiserror::Error, Clone, PartialEq, Eq)]
pub enum RegistryError {
    #[error("unknown server {name:?} (configured: {configured})")]
    UnknownServer { name: String, configured: String },
    #[error("upstream {name:?} unavailable: {reason} (retry in {wait}s)")]
    Unavailable {
        name: String,
        reason: String,
        wait: u64,
    },
    #[error("upstream {name:?}: {message}")]
    Upstream { name: String, message: String },
    #[error("upstream {name:?} configuration changed")]
    Changed { name: String },
    #[error("upstream {name:?}: {message}")]
    Operation { name: String, message: String },
}

pub struct RegistryOptions {
    pub idle_timeout: Duration,
    pub connect_timeout: Duration,
    pub call_timeout: Duration,
    pub schema_ttl: Duration,
    pub max_tool_pages: usize,
    pub sweep_interval: Duration,
    pub dialer: Dialer,
    pub now: Arc<dyn Fn() -> SystemTime + Send + Sync>,
}

impl RegistryOptions {
    pub fn new(dialer: Dialer) -> Self {
        Self {
            idle_timeout: Duration::from_secs(60),
            connect_timeout: Duration::from_secs(10),
            call_timeout: Duration::from_secs(120),
            schema_ttl: Duration::from_secs(300),
            max_tool_pages: crate::config::DEFAULT_MAX_TOOL_PAGES,
            sweep_interval: Duration::from_secs(5),
            dialer,
            now: Arc::new(SystemTime::now),
        }
    }

    pub fn from_config(cfg: &Config, dialer: Dialer) -> Self {
        Self {
            idle_timeout: cfg.idle_timeout,
            connect_timeout: cfg.connect_timeout,
            call_timeout: cfg.call_timeout,
            schema_ttl: cfg.schema_ttl,
            max_tool_pages: cfg.max_tool_pages,
            sweep_interval: Duration::from_secs(5),
            dialer,
            now: Arc::new(SystemTime::now),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamState {
    Up,
    Idle,
    Down,
    Unknown,
}

impl UpstreamState {
    pub fn as_str(self) -> &'static str {
        match self {
            UpstreamState::Up => "up",
            UpstreamState::Idle => "idle",
            UpstreamState::Down => "down",
            UpstreamState::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdateDiff {
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub name: String,
    pub transport: String,
    pub state: UpstreamState,
    pub tools: usize,
    pub latency_ms: Option<i64>,
    pub last_ok: Option<SystemTime>,
    pub last_error: Option<String>,
    pub retry_in_s: u64,
}

struct Entry {
    name: String,
    cfg: Upstream,
    connect_lock: tokio::sync::Mutex<()>,
    state: Mutex<EntryState>,
}

struct EntryState {
    retired: bool,
    session: Option<Arc<dyn Session>>,
    inflight: usize,
    last_used: SystemTime,
    last_ok: Option<SystemTime>,
    last_err: Option<String>,
    last_err_at: Option<SystemTime>,
    latency: Option<Duration>,
    backoff: Duration,
    backoff_until: Option<SystemTime>,
    tools: Option<Vec<Tool>>,
    tools_at: Option<SystemTime>,
}

pub struct Registry {
    opts: RegistryOptions,
    servers: RwLock<HashMap<String, Arc<Entry>>>,
    names: RwLock<Vec<String>>,
    stop_tx: watch::Sender<bool>,
    sweeper: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

fn normalize_upstream(u: &Upstream) -> Upstream {
    let mut u = u.clone();
    u.upload_requires_any = Some(u.upload_requires_any());
    u
}

fn new_entry(name: &str, cfg: &Upstream, now: SystemTime) -> Arc<Entry> {
    Arc::new(Entry {
        name: name.to_string(),
        cfg: normalize_upstream(cfg),
        connect_lock: tokio::sync::Mutex::new(()),
        state: Mutex::new(EntryState {
            retired: false,
            session: None,
            inflight: 0,
            last_used: now,
            last_ok: None,
            last_err: None,
            last_err_at: None,
            latency: None,
            backoff: Duration::ZERO,
            backoff_until: None,
            tools: None,
            tools_at: None,
        }),
    })
}

impl Registry {
    pub fn new(cfg: &Config, mut opts: RegistryOptions) -> Self {
        if opts.sweep_interval.is_zero() {
            opts.sweep_interval = Duration::from_secs(5);
        }
        let now = (opts.now)();
        let mut servers = HashMap::new();
        let mut names = Vec::with_capacity(cfg.servers.len());
        for (name, u) in &cfg.servers {
            servers.insert(name.clone(), new_entry(name, u, now));
            names.push(name.clone());
        }
        names.sort();
        let (stop_tx, _) = watch::channel(false);
        Self {
            opts,
            servers: RwLock::new(servers),
            names: RwLock::new(names),
            stop_tx,
            sweeper: Mutex::new(None),
        }
    }

    fn now(&self) -> SystemTime {
        (self.opts.now)()
    }

    pub fn names(&self) -> Vec<String> {
        self.names.read().unwrap().clone()
    }

    pub fn has_server(&self, name: &str) -> bool {
        self.servers.read().unwrap().contains_key(name)
    }

    pub fn upstream(&self, name: &str) -> Option<Upstream> {
        self.servers
            .read()
            .unwrap()
            .get(name)
            .map(|e| e.cfg.clone())
    }

    pub fn call_timeout(&self) -> Duration {
        self.opts.call_timeout
    }

    pub fn allowed(&self, name: &str, tool: &str) -> bool {
        let Some(entry) = self.servers.read().unwrap().get(name).cloned() else {
            return false;
        };
        let matches = |patterns: &[String]| {
            patterns
                .iter()
                .any(|p| p == "*" || p.as_str() == tool)
        };
        if matches(&entry.cfg.deny) {
            return false;
        }
        if entry.cfg.allow.is_empty() {
            return true;
        }
        matches(&entry.cfg.allow)
    }

    fn lookup(&self, name: &str) -> Result<Arc<Entry>, RegistryError> {
        if let Some(entry) = self.servers.read().unwrap().get(name).cloned() {
            return Ok(entry);
        }
        let configured = self.names.read().unwrap().join(", ");
        Err(RegistryError::UnknownServer {
            name: name.to_string(),
            configured,
        })
    }

    /// Reconcile the upstream table with a reloaded configuration. Unchanged
    /// upstreams keep their sessions; changed/removed entries retire and close
    /// once no call is using them.
    pub fn update(&self, cfg: &Config) -> UpdateDiff {
        let now = self.now();
        let mut diff = UpdateDiff::default();
        let mut retired = Vec::new();
        let old = self.servers.read().unwrap().clone();
        let mut next = HashMap::with_capacity(cfg.servers.len());
        for (name, u) in &cfg.servers {
            let normalized = normalize_upstream(u);
            if let Some(prev) = old.get(name) {
                if prev.cfg == normalized {
                    next.insert(name.clone(), Arc::clone(prev));
                    continue;
                }
                retired.push(Arc::clone(prev));
                diff.changed.push(name.clone());
            } else {
                diff.added.push(name.clone());
            }
            next.insert(name.clone(), new_entry(name, &normalized, now));
        }
        for (name, prev) in &old {
            if !next.contains_key(name) {
                retired.push(Arc::clone(prev));
                diff.removed.push(name.clone());
            }
        }
        let mut names: Vec<String> = next.keys().cloned().collect();
        names.sort();
        diff.added.sort();
        diff.changed.sort();
        diff.removed.sort();
        *self.servers.write().unwrap() = next;
        *self.names.write().unwrap() = names;
        for entry in retired {
            self.retire(entry);
        }
        diff
    }

    fn retire(&self, entry: Arc<Entry>) {
        let session = {
            let mut st = entry.state.lock().unwrap();
            st.retired = true;
            if st.inflight == 0 {
                st.session.take()
            } else {
                None
            }
        };
        if let Some(session) = session {
            spawn_close(session);
        }
    }

    /// Run an operation while holding a live session reference. An operation
    /// error is treated as a transport error (drop session, arm backoff).
    pub async fn with_session<T, E, F, Fut>(&self, name: &str, op: F) -> Result<T, RegistryError>
    where
        F: FnOnce(Arc<dyn Session>) -> Fut,
        Fut: Future<Output = Result<T, E>>,
        E: std::fmt::Display,
    {
        let (entry, session) = self.acquire(name).await?;
        let start = self.now();
        match op(session).await {
            Ok(value) => {
                let elapsed = self.now().duration_since(start).unwrap_or_default();
                self.release(&entry, None, Some(elapsed));
                Ok(value)
            }
            Err(err) => {
                let message = err.to_string();
                self.release(&entry, Some(message.clone()), None);
                Err(RegistryError::Operation {
                    name: name.to_string(),
                    message,
                })
            }
        }
    }

    pub async fn call_tool(
        &self,
        name: &str,
        tool: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, RegistryError> {
        self.call_tool_with_timeout(name, tool, arguments, self.opts.call_timeout)
            .await
    }

    pub async fn call_tool_with_timeout(
        &self,
        name: &str,
        tool: &str,
        arguments: Option<JsonObject>,
        timeout: Duration,
    ) -> Result<CallToolResult, RegistryError> {
        let tool = tool.to_string();
        self.with_session(name, move |session| async move {
            match tokio::time::timeout(timeout, session.call_tool(&tool, arguments)).await {
                Ok(result) => result,
                Err(_) => Err("call timeout".to_string()),
            }
        })
        .await
    }

    /// Return the upstream tool catalog, cached for `schema_ttl`.
    pub async fn tools(&self, name: &str) -> Result<Vec<Tool>, RegistryError> {
        let entry = self.lookup(name)?;
        let now = self.now();
        {
            let st = entry.state.lock().unwrap();
            if let (Some(tools), Some(at)) = (&st.tools, st.tools_at) {
                if now.duration_since(at).unwrap_or_default() < self.opts.schema_ttl {
                    return Ok(tools.clone());
                }
            }
        }
        let tools = self.fetch_tools(name).await?;
        let mut st = entry.state.lock().unwrap();
        st.tools = Some(tools.clone());
        st.tools_at = Some(self.now());
        Ok(tools)
    }

    /// Bypass the schema cache, connect if needed and refresh the tool catalog.
    pub async fn probe(&self, name: &str) -> Result<Vec<Tool>, RegistryError> {
        let entry = self.lookup(name)?;
        let tools = self.fetch_tools(name).await?;
        let mut st = entry.state.lock().unwrap();
        st.tools = Some(tools.clone());
        st.tools_at = Some(self.now());
        Ok(tools)
    }

    async fn fetch_tools(&self, name: &str) -> Result<Vec<Tool>, RegistryError> {
        let timeout = self.opts.call_timeout;
        let max_pages = self.opts.max_tool_pages;
        self.with_session(name, move |session| async move {
            match tokio::time::timeout(timeout, session.list_tools(max_pages)).await {
                Ok(result) => result,
                Err(_) => Err("list_tools timeout".to_string()),
            }
        })
        .await
    }

    async fn acquire(&self, name: &str) -> Result<(Arc<Entry>, Arc<dyn Session>), RegistryError> {
        let entry = self.lookup(name)?;
        let now = self.now();
        {
            let mut st = entry.state.lock().unwrap();
            if st.retired {
                return Err(RegistryError::Changed {
                    name: entry.name.clone(),
                });
            }
            if let Some(session) = st.session.clone() {
                st.inflight += 1;
                st.last_used = now;
                return Ok((Arc::clone(&entry), session));
            }
            if let Some(err) = backoff_unavailable(&entry, &st, now) {
                return Err(err);
            }
        }

        let _connect_guard = entry.connect_lock.lock().await;
        {
            let now = self.now();
            let mut st = entry.state.lock().unwrap();
            if st.retired {
                return Err(RegistryError::Changed {
                    name: entry.name.clone(),
                });
            }
            if let Some(session) = st.session.clone() {
                st.inflight += 1;
                st.last_used = now;
                return Ok((Arc::clone(&entry), session));
            }
            if let Some(err) = backoff_unavailable(&entry, &st, now) {
                return Err(err);
            }
        }

        let start = self.now();
        let dial = (self.opts.dialer)(&entry.name, &entry.cfg);
        let result = match tokio::time::timeout(self.opts.connect_timeout, dial).await {
            Ok(res) => res,
            Err(_) => Err("connect timeout".to_string()),
        };
        let session = match result {
            Ok(session) => session,
            Err(message) => {
                let mut st = entry.state.lock().unwrap();
                record_failure(&mut st, message.clone(), self.now());
                return Err(RegistryError::Upstream {
                    name: entry.name.clone(),
                    message,
                });
            }
        };

        let mut st = entry.state.lock().unwrap();
        if st.retired {
            drop(st);
            spawn_close(session);
            return Err(RegistryError::Changed {
                name: entry.name.clone(),
            });
        }
        let now = self.now();
        st.session = Some(Arc::clone(&session));
        st.inflight = 1;
        st.last_used = now;
        st.last_ok = Some(now);
        st.latency = Some(now.duration_since(start).unwrap_or_default());
        st.last_err = None;
        st.backoff = Duration::ZERO;
        st.backoff_until = None;
        Ok((Arc::clone(&entry), session))
    }

    fn release(&self, entry: &Arc<Entry>, err: Option<String>, elapsed: Option<Duration>) {
        let now = self.now();
        let to_close = {
            let mut st = entry.state.lock().unwrap();
            st.inflight = st.inflight.saturating_sub(1);
            st.last_used = now;
            let had_err = err.is_some();
            if let Some(message) = err {
                record_failure(&mut st, message, now);
            } else {
                st.last_ok = Some(now);
                if let Some(elapsed) = elapsed {
                    st.latency = Some(elapsed);
                }
            }
            if st.inflight == 0 && st.session.is_some() && (had_err || st.retired) {
                st.session.take()
            } else {
                None
            }
        };
        if let Some(session) = to_close {
            spawn_close(session);
        }
    }

    pub fn snapshot(&self) -> Vec<Snapshot> {
        let now = self.now();
        let names = self.names();
        let servers = self.servers.read().unwrap().clone();
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let Some(entry) = servers.get(&name) else {
                continue;
            };
            let st = entry.state.lock().unwrap();
            let mut snap = Snapshot {
                name: name.clone(),
                transport: entry.cfg.transport.clone(),
                state: UpstreamState::Unknown,
                tools: st.tools.as_ref().map(Vec::len).unwrap_or(0),
                latency_ms: None,
                last_ok: st.last_ok,
                last_error: None,
                retry_in_s: 0,
            };
            if st.session.is_some() {
                snap.state = UpstreamState::Up;
            } else if let Some(err) = &st.last_err {
                let failed = st
                    .last_err_at
                    .map(|err_at| st.last_ok.map_or(true, |ok| err_at > ok))
                    .unwrap_or(false);
                if failed {
                    snap.state = UpstreamState::Down;
                    snap.last_error = Some(err.clone());
                    if let Some(u) = st.backoff_until {
                        if u > now {
                            snap.retry_in_s = u
                                .duration_since(now)
                                .unwrap_or_default()
                                .as_secs_f64()
                                .round()
                                .max(1.0) as u64;
                        }
                    }
                } else if st.last_ok.is_some() {
                    snap.state = UpstreamState::Idle;
                }
            } else if st.last_ok.is_some() {
                snap.state = UpstreamState::Idle;
            }
            if let Some(latency) = st.latency {
                if !latency.is_zero() {
                    snap.latency_ms = Some(latency.as_millis() as i64);
                }
            }
            out.push(snap);
        }
        out
    }

    pub fn start(self: &Arc<Self>) {
        if self.sweeper.lock().unwrap().is_some() {
            return;
        }
        let mut rx = self.stop_tx.subscribe();
        let reg = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(reg.opts.sweep_interval);
            ticker.tick().await; // first tick is immediate; wait one interval first
            loop {
                tokio::select! {
                    _ = rx.changed() => break,
                    _ = ticker.tick() => reg.sweep(),
                }
            }
        });
        *self.sweeper.lock().unwrap() = Some(handle);
    }

    fn sweep(&self) {
        let now = self.now();
        let entries: Vec<Arc<Entry>> = self
            .servers
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for entry in entries {
            let idle = entry
                .cfg
                .effective_idle_timeout(self.opts.idle_timeout);
            let session = {
                let mut st = entry.state.lock().unwrap();
                if st.session.is_some() && st.inflight == 0 {
                    let elapsed = now.duration_since(st.last_used).unwrap_or_default();
                    if elapsed >= idle {
                        st.session.take()
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(session) = session {
                spawn_close(session);
            }
        }
    }

    pub async fn close(&self) {
        let _ = self.stop_tx.send(true);
        let handle = self.sweeper.lock().unwrap().take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        let entries: Vec<Arc<Entry>> = self
            .servers
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for entry in entries {
            let session = entry.state.lock().unwrap().session.take();
            if let Some(session) = session {
                let _ = session.close().await;
            }
        }
    }
}

fn backoff_unavailable(
    entry: &Entry,
    st: &EntryState,
    now: SystemTime,
) -> Option<RegistryError> {
    let until = st.backoff_until?;
    if now >= until {
        return None;
    }
    let reason = st
        .last_err
        .clone()
        .unwrap_or_else(|| "no connection".to_string());
    let wait = until
        .duration_since(now)
        .unwrap_or_default()
        .as_secs_f64()
        .round()
        .max(1.0) as u64;
    Some(RegistryError::Unavailable {
        name: entry.name.clone(),
        reason,
        wait,
    })
}

fn record_failure(st: &mut EntryState, message: String, now: SystemTime) {
    st.last_err = Some(message);
    st.last_err_at = Some(now);
    if st.backoff.is_zero() {
        st.backoff = BACKOFF_INITIAL;
    } else if st.backoff < BACKOFF_MAX {
        st.backoff = (st.backoff * 2).min(BACKOFF_MAX);
    }
    st.backoff_until = Some(now + st.backoff);
}

fn spawn_close(session: Arc<dyn Session>) {
    tokio::spawn(async move {
        let _ = session.close().await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::config::Config;

    struct FakeSession {
        closed: AtomicBool,
    }

    impl FakeSession {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                closed: AtomicBool::new(false),
            })
        }

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Session for FakeSession {
        async fn list_tools(&self, _max_pages: usize) -> Result<Vec<Tool>, String> {
            Ok(vec![])
        }

        async fn call_tool(
            &self,
            _name: &str,
            _arguments: Option<JsonObject>,
        ) -> Result<CallToolResult, String> {
            Ok(CallToolResult::success(vec![]))
        }

        async fn close(&self) -> Result<(), String> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    fn cfg_with(servers: &[(&str, Upstream)]) -> Config {
        let mut cfg: Config = serde_json::from_str(r#"{"servers":{}}"#).unwrap();
        for (name, up) in servers {
            cfg.servers.insert((*name).to_string(), up.clone());
        }
        cfg
    }

    fn http(url: &str) -> Upstream {
        Upstream {
            transport: "http".into(),
            url: url.into(),
            upload: None,
            headers: Default::default(),
            command: vec![],
            env: Default::default(),
            cwd: String::new(),
            allow: vec![],
            deny: vec![],
            idle_timeout: None,
            upload_requires_any: None,
        }
    }

    fn ok_op() -> impl Future<Output = Result<(), String>> {
        async { Ok(()) }
    }

    async fn yield_until(mut f: impl FnMut() -> bool) {
        for _ in 0..1000 {
            if f() {
                return;
            }
            tokio::task::yield_now().await;
        }
        panic!("condition not reached");
    }

    #[tokio::test]
    async fn concurrent_calls_share_one_connection() {
        let dials = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = watch::channel(false);
        let dials2 = Arc::clone(&dials);
        let dialer: Dialer = Arc::new(move |_name, _cfg| {
            dials2.fetch_add(1, Ordering::SeqCst);
            let mut rx = release_rx.clone();
            Box::pin(async move {
                while !*rx.borrow() {
                    if rx.changed().await.is_err() {
                        break;
                    }
                }
                Ok(FakeSession::new() as Arc<dyn Session>)
            })
        });
        let reg = Arc::new(Registry::new(
            &cfg_with(&[("up", http("http://h"))]),
            RegistryOptions::new(dialer),
        ));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let reg = Arc::clone(&reg);
            tasks.push(tokio::spawn(async move {
                reg.with_session("up", |_s| async { Ok::<_, String>(()) })
                    .await
            }));
        }
        tokio::task::yield_now().await;
        while dials.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        release_tx.send(true).unwrap();
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        assert_eq!(dials.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn backoff_blocks_retry_until_deadline() {
        let dials = Arc::new(AtomicUsize::new(0));
        let dials2 = Arc::clone(&dials);
        let dialer: Dialer = Arc::new(move |_name, _cfg| {
            dials2.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err("connection refused".to_string()) })
        });
        let clock = Arc::new(Mutex::new(SystemTime::UNIX_EPOCH));
        let clk = Arc::clone(&clock);
        let mut opts = RegistryOptions::new(dialer);
        opts.now = Arc::new(move || *clk.lock().unwrap());
        let reg = Registry::new(&cfg_with(&[("up", http("http://h"))]), opts);

        assert!(reg.with_session("up", |_s| ok_op()).await.is_err());
        let err = reg.with_session("up", |_s| ok_op()).await.unwrap_err();
        assert!(matches!(err, RegistryError::Unavailable { .. }), "{err}");
        assert_eq!(dials.load(Ordering::SeqCst), 1);

        *clock.lock().unwrap() += Duration::from_secs(6);
        assert!(reg.with_session("up", |_s| ok_op()).await.is_err());
        assert_eq!(dials.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn concurrent_failed_connect_does_not_bypass_backoff() {
        let dials = Arc::new(AtomicUsize::new(0));
        let dials2 = Arc::clone(&dials);
        let dialer: Dialer = Arc::new(move |_name, _cfg| {
            dials2.fetch_add(1, Ordering::SeqCst);
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(50)).await;
                Err("connection refused".to_string())
            })
        });
        let reg = Arc::new(Registry::new(
            &cfg_with(&[("up", http("http://h"))]),
            RegistryOptions::new(dialer),
        ));
        let first = {
            let reg = Arc::clone(&reg);
            tokio::spawn(async move { reg.with_session("up", |_s| ok_op()).await })
        };
        yield_until(|| dials.load(Ordering::SeqCst) == 1).await;
        let second = {
            let reg = Arc::clone(&reg);
            tokio::spawn(async move { reg.with_session("up", |_s| ok_op()).await })
        };
        let second = second.await.unwrap();
        let _ = first.await.unwrap();
        assert!(matches!(second, Err(RegistryError::Unavailable { .. })), "{second:?}");
        assert_eq!(dials.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn acquire_uses_fresh_timestamp_after_waiting_for_connect_lock() {
        let dialer: Dialer = Arc::new(|_name, _cfg| {
            Box::pin(async { Err("unused".to_string()) })
        });
        let clock = Arc::new(Mutex::new(SystemTime::UNIX_EPOCH));
        let clk = Arc::clone(&clock);
        let mut opts = RegistryOptions::new(dialer);
        opts.now = Arc::new(move || *clk.lock().unwrap());
        let reg = Arc::new(Registry::new(
            &cfg_with(&[("up", http("http://h"))]),
            opts,
        ));
        let entry = reg.lookup("up").unwrap();
        let guard = entry.connect_lock.lock().await;
        let reg2 = Arc::clone(&reg);
        let handle = tokio::spawn(async move { reg2.acquire("up").await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        *clock.lock().unwrap() += Duration::from_secs(10);
        entry.state.lock().unwrap().session = Some(FakeSession::new() as Arc<dyn Session>);
        drop(guard);
        let _ = handle.await.unwrap().unwrap();
        let used = entry.state.lock().unwrap().last_used;
        assert_eq!(used, SystemTime::UNIX_EPOCH + Duration::from_secs(10));
    }

    #[tokio::test]
    async fn failed_upstream_stays_down_after_backoff_expires() {
        let dialer: Dialer = Arc::new(|_name, _cfg| {
            Box::pin(async { Err("connection refused".to_string()) })
        });
        let clock = Arc::new(Mutex::new(SystemTime::UNIX_EPOCH));
        let clk = Arc::clone(&clock);
        let mut opts = RegistryOptions::new(dialer);
        opts.now = Arc::new(move || *clk.lock().unwrap());
        let reg = Registry::new(&cfg_with(&[("up", http("http://h"))]), opts);
        assert!(reg.with_session("up", |_s| ok_op()).await.is_err());
        let during = reg.snapshot()[0].clone();
        assert_eq!(during.state, UpstreamState::Down);
        assert_eq!(during.last_error.as_deref(), Some("connection refused"));
        assert!(during.retry_in_s > 0);

        *clock.lock().unwrap() += Duration::from_secs(6);
        let after = reg.snapshot()[0].clone();
        assert_eq!(after.state, UpstreamState::Down);
        assert_eq!(after.last_error.as_deref(), Some("connection refused"));
        assert_eq!(after.retry_in_s, 0);
    }

    #[tokio::test]
    async fn idle_sweep_uses_per_upstream_override() {
        let mut long = http("http://h");
        long.idle_timeout = Some(Duration::from_secs(60));
        let clock = Arc::new(Mutex::new(SystemTime::UNIX_EPOCH));
        let clk = Arc::clone(&clock);
        let made: Arc<Mutex<Vec<Arc<FakeSession>>>> = Arc::new(Mutex::new(Vec::new()));
        let made2 = Arc::clone(&made);
        let dialer: Dialer = Arc::new(move |_name, _cfg| {
            let s = FakeSession::new();
            made2.lock().unwrap().push(Arc::clone(&s));
            Box::pin(async move { Ok(s as Arc<dyn Session>) })
        });
        let mut opts = RegistryOptions::new(dialer);
        opts.idle_timeout = Duration::from_millis(20);
        opts.now = Arc::new(move || *clk.lock().unwrap());
        let reg = Registry::new(
            &cfg_with(&[("short", http("http://h")), ("long", long)]),
            opts,
        );
        for name in ["short", "long"] {
            reg.with_session(name, |_s| ok_op()).await.unwrap();
        }
        let sessions = made.lock().unwrap().clone();
        *clock.lock().unwrap() += Duration::from_millis(30);
        reg.sweep();
        yield_until(|| sessions[0].is_closed()).await;
        assert!(!sessions[1].is_closed());
        *clock.lock().unwrap() += Duration::from_secs(61);
        reg.sweep();
        yield_until(|| sessions[1].is_closed()).await;
    }

    #[tokio::test]
    async fn update_reconciles_upstreams() {
        let dials: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        let sessions: Arc<Mutex<HashMap<String, Arc<FakeSession>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let d2 = Arc::clone(&dials);
        let s2 = Arc::clone(&sessions);
        let dialer: Dialer = Arc::new(move |name, _cfg| {
            *d2.lock().unwrap().entry(name.to_string()).or_default() += 1;
            let s = FakeSession::new();
            s2.lock().unwrap().insert(name.to_string(), Arc::clone(&s));
            Box::pin(async move { Ok(s as Arc<dyn Session>) })
        });
        let reg = Registry::new(
            &cfg_with(&[
                ("keep", http("http://h/keep")),
                ("drop", http("http://h/drop")),
                ("change", http("http://h/change")),
            ]),
            RegistryOptions::new(dialer),
        );
        for name in ["keep", "drop", "change"] {
            reg.with_session(name, |_s| ok_op()).await.unwrap();
        }
        let keep_sess = sessions.lock().unwrap()["keep"].clone();
        let drop_sess = sessions.lock().unwrap()["drop"].clone();
        let change_sess = sessions.lock().unwrap()["change"].clone();

        let diff = reg.update(&cfg_with(&[
            ("keep", http("http://h/keep")),
            ("change", http("http://h/change2")),
            ("new", http("http://h/new")),
        ]));
        assert_eq!(diff.added, vec!["new"]);
        assert_eq!(diff.changed, vec!["change"]);
        assert_eq!(diff.removed, vec!["drop"]);
        assert_eq!(reg.names(), vec!["change", "keep", "new"]);
        yield_until(|| drop_sess.is_closed() && change_sess.is_closed()).await;
        assert!(!keep_sess.is_closed());

        reg.with_session("keep", |_s| ok_op()).await.unwrap();
        assert_eq!(dials.lock().unwrap()["keep"], 1);
        reg.with_session("new", |_s| ok_op()).await.unwrap();
        assert_eq!(dials.lock().unwrap()["new"], 1);
        assert!(matches!(
            reg.with_session("drop", |_s| ok_op()).await,
            Err(RegistryError::UnknownServer { .. })
        ));
    }

    #[tokio::test]
    async fn snapshot_states_and_allowed() {
        let fail = Arc::new(AtomicBool::new(false));
        let fail2 = Arc::clone(&fail);
        let dialer: Dialer = Arc::new(move |_name, _cfg| {
            let fail = fail2.load(Ordering::SeqCst);
            Box::pin(async move {
                if fail {
                    Err("boom".to_string())
                } else {
                    Ok(FakeSession::new() as Arc<dyn Session>)
                }
            })
        });
        let mut up = http("http://h");
        up.allow = vec!["read".into()];
        up.deny = vec!["write".into()];
        let reg = Arc::new(Registry::new(
            &cfg_with(&[("up", up)]),
            RegistryOptions::new(dialer),
        ));
        assert_eq!(reg.snapshot()[0].state, UpstreamState::Unknown);
        reg.with_session("up", |_s| ok_op()).await.unwrap();
        assert_eq!(reg.snapshot()[0].state, UpstreamState::Up);
        assert!(reg.allowed("up", "read"));
        assert!(!reg.allowed("up", "write"));
        assert!(!reg.allowed("missing", "read"));

        fail.store(true, Ordering::SeqCst);
        // Force the next call to be a fresh connect by closing the session.
        reg.close().await;
        let snap = {
            let dialer: Dialer = {
                let fail2 = Arc::clone(&fail);
                Arc::new(move |_n, _c| {
                    let fail = fail2.load(Ordering::SeqCst);
                    Box::pin(async move {
                        if fail {
                            Err("boom".to_string())
                        } else {
                            Ok(FakeSession::new() as Arc<dyn Session>)
                        }
                    })
                })
            };
            let reg2 = Registry::new(
                &cfg_with(&[("up", http("http://h"))]),
                RegistryOptions::new(dialer),
            );
            let _ = reg2.with_session("up", |_s| ok_op()).await;
            reg2.snapshot()[0].clone()
        };
        assert_eq!(snap.state, UpstreamState::Down);
        assert_eq!(snap.last_error.as_deref(), Some("boom"));
        assert!(snap.retry_in_s > 0);
    }
}
