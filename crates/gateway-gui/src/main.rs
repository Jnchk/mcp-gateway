#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use eframe::egui;
use gateway_api::{
    Event, EventPoll, ServerState, State, StatusResponse, UpstreamListResponse,
};
use serde_json::Value;

mod settings;
use settings::{GuiSettings, ResolvedSettings};

const NEW_UPSTREAM_TEMPLATE: &str = r#"{
  "transport": "http",
  "url": "http://127.0.0.1:8080/mcp"
}"#;
const GUI_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Status,
    Upstreams,
    Config,
}

enum Command {
    Refresh,
    Reload,
    LoadConfig,
    SaveConfig {
        config: Value,
        if_match: Option<u64>,
    },
    LoadUpstreams,
    Probe(String),
    PutUpstream {
        name: String,
        config: Value,
        if_match: Option<u64>,
    },
    DeleteUpstream {
        name: String,
        if_match: Option<u64>,
    },
}

enum Update {
    Status(Result<StatusResponse, String>),
    Reloaded(Result<State, String>),
    Config(Result<gateway_api::ConfigResponse, String>),
    ConfigSaved(Result<State, String>),
    Upstreams(Result<UpstreamListResponse, String>),
    UpstreamSaved(Result<State, String>),
    UpstreamDeleted(Result<State, String>),
    Probed(Result<gateway_api::ProbeResponse, String>),
    Event(Event),
}

struct Session {
    cmd_tx: Sender<Command>,
    stop: Arc<AtomicBool>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

struct App {
    settings: GuiSettings,
    settings_path: Option<PathBuf>,
    settings_warning: Option<String>,
    settings_from_file: bool,
    settings_env_override: bool,
    session: Option<Session>,
    tab: Tab,
    latest: Option<StatusResponse>,
    upstreams: Option<UpstreamListResponse>,
    upstream_selected: Option<String>,
    upstream_name: String,
    upstream_editor: String,
    config: Option<gateway_api::ConfigResponse>,
    config_editor: String,
    poll_error: Option<String>,
    action_error: Option<String>,
    notice: Option<String>,
    upd_rx: Receiver<Update>,
}

impl App {
    fn new() -> Self {
        let resolved: ResolvedSettings = settings::load_current();
        let (_, upd_rx) = mpsc::channel();
        let mut app = Self {
            settings: resolved.settings,
            settings_path: resolved.path,
            settings_warning: resolved.warning,
            settings_from_file: resolved.from_file,
            settings_env_override: resolved.env_override,
            session: None,
            tab: Tab::Status,
            latest: None,
            upstreams: None,
            upstream_selected: None,
            upstream_name: String::new(),
            upstream_editor: NEW_UPSTREAM_TEMPLATE.to_string(),
            config: None,
            config_editor: String::new(),
            poll_error: None,
            action_error: None,
            notice: None,
            upd_rx,
        };
        if !app.settings.token.is_empty() {
            app.connect();
        } else {
            app.notice = Some(
                "Enter the management URL and admin token, then click Connect.".to_string(),
            );
        }
        app
    }

    fn connect(&mut self) {
        match gateway_api::Client::with_timeout(
            &self.settings.url,
            self.settings.token.clone(),
            GUI_REQUEST_TIMEOUT,
        ) {
            Ok(client) => {
                let (cmd_tx, cmd_rx) = mpsc::channel();
                let (upd_tx, upd_rx) = mpsc::channel();
                let stop = Arc::new(AtomicBool::new(false));
                let url = self.settings.url.clone();
                let token = self.settings.token.clone();
                spawn_event_thread(url, token, upd_tx.clone(), Arc::clone(&stop));
                let worker_stop = Arc::clone(&stop);
                thread::spawn(move || worker(client, cmd_rx, upd_tx, worker_stop));
                self.session = Some(Session { cmd_tx, stop });
                self.upd_rx = upd_rx;
                self.latest = None;
                self.upstreams = None;
                self.upstream_selected = None;
                self.config = None;
                self.config_editor.clear();
                self.poll_error = None;
                self.action_error = None;
                self.notice = Some(format!("connecting to {}", self.settings.url));
                self.send(Command::LoadUpstreams);
            }
            Err(err) => {
                self.session = None;
                self.action_error = Some(err.to_string());
            }
        }
    }

    fn save_settings(&mut self) {
        let Some(path) = self.settings_path.clone() else {
            self.action_error = Some(
                "cannot resolve platform config directory for GUI settings".to_string(),
            );
            return;
        };
        match settings::save_to(&path, &self.settings) {
            Ok(()) => {
                self.action_error = None;
                self.notice = Some(format!("saved settings to {}", path.display()));
            }
            Err(err) => self.action_error = Some(err),
        }
    }

    fn send(&self, cmd: Command) {
        if let Some(session) = &self.session {
            let _ = session.cmd_tx.send(cmd);
        }
    }

    fn current_rev(&self) -> Option<u64> {
        self.latest
            .as_ref()
            .map(|s| s.config_rev)
            .or_else(|| self.upstreams.as_ref().map(|u| u.state.config_rev))
            .or_else(|| self.config.as_ref().map(|c| c.state.config_rev))
    }

    fn drain_updates(&mut self) {
        loop {
            match self.upd_rx.try_recv() {
                Ok(Update::Status(Ok(status))) => {
                    self.latest = Some(status);
                    self.poll_error = None;
                }
                Ok(Update::Status(Err(err))) => {
                    self.poll_error = Some(err);
                }
                Ok(Update::Reloaded(Ok(state))) => {
                    self.action_error = None;
                    self.notice = Some(format!("config reload requested (rev {})", state.config_rev));
                    self.send(Command::LoadConfig);
                }
                Ok(Update::Reloaded(Err(err))) => {
                    self.action_error = Some(format!("reload: {err}"));
                }
                Ok(Update::Config(Ok(cfg))) => {
                    self.config_editor = pretty_json(&cfg.config);
                    self.config = Some(cfg);
                    self.action_error = None;
                }
                Ok(Update::Config(Err(err))) => {
                    self.action_error = Some(format!("config: {err}"));
                }
                Ok(Update::ConfigSaved(Ok(state))) => {
                    self.action_error = None;
                    self.notice = Some(format!("config saved (rev {})", state.config_rev));
                    self.send(Command::Refresh);
                    self.send(Command::LoadConfig);
                    self.send(Command::LoadUpstreams);
                }
                Ok(Update::ConfigSaved(Err(err))) => {
                    self.action_error = Some(format!("save config: {err}"));
                }
                Ok(Update::Upstreams(Ok(list))) => {
                    self.upstreams = Some(list);
                }
                Ok(Update::Upstreams(Err(err))) => {
                    self.action_error = Some(format!("upstreams: {err}"));
                }
                Ok(Update::UpstreamSaved(Ok(state))) => {
                    self.action_error = None;
                    self.notice = Some(format!("upstream saved (rev {})", state.config_rev));
                    self.send(Command::Refresh);
                    self.send(Command::LoadUpstreams);
                }
                Ok(Update::UpstreamSaved(Err(err))) => {
                    self.action_error = Some(format!("save upstream: {err}"));
                }
                Ok(Update::UpstreamDeleted(Ok(state))) => {
                    self.action_error = None;
                    self.notice = Some(format!("upstream deleted (rev {})", state.config_rev));
                    self.upstream_selected = None;
                    self.upstream_name.clear();
                    self.upstream_editor = NEW_UPSTREAM_TEMPLATE.to_string();
                    self.send(Command::Refresh);
                    self.send(Command::LoadUpstreams);
                }
                Ok(Update::UpstreamDeleted(Err(err))) => {
                    self.action_error = Some(format!("delete upstream: {err}"));
                }
                Ok(Update::Probed(Ok(probe))) => {
                    self.action_error = None;
                    self.notice = Some(format!(
                        "probe {}: {} tools ({})",
                        probe.name,
                        probe.tools,
                        probe.status.state.as_str()
                    ));
                    self.send(Command::Refresh);
                    self.send(Command::LoadUpstreams);
                }
                Ok(Update::Probed(Err(err))) => {
                    self.action_error = Some(format!("probe: {err}"));
                }
                Ok(Update::Event(event)) => {
                    let detail = event
                        .error
                        .as_deref()
                        .map(|err| format!(": {}", truncate(err, 120)))
                        .unwrap_or_default();
                    self.notice = Some(format!(
                        "event {} (rev {}){detail}",
                        event.kind, event.config_rev
                    ));
                    self.send(Command::Refresh);
                    self.send(Command::LoadUpstreams);
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        let mut do_connect = false;
        let mut do_save = false;

        ui.horizontal(|ui| {
            ui.heading("mcp-gateway");
            if let Some(session) = &self.session {
                let _ = session;
                ui.label(egui::RichText::new(&self.settings.url).weak());
            } else {
                ui.label(egui::RichText::new("disconnected").weak());
            }
        });
        let settings_label = if self.settings_from_file {
            "Connection settings (loaded from file)"
        } else if self.settings_env_override {
            "Connection settings (environment overrides)"
        } else {
            "Connection settings"
        };
        egui::CollapsingHeader::new(settings_label)
            .default_open(self.session.is_none())
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Management URL");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.url)
                            .desired_width(360.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Admin token  ");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.settings.token)
                            .password(true)
                            .desired_width(360.0),
                    );
                });
                ui.horizontal(|ui| {
                    if ui.button("Connect").clicked() {
                        do_connect = true;
                    }
                    if ui.button("Save settings").clicked() {
                        do_save = true;
                    }
                    if let Some(path) = &self.settings_path {
                        ui.label(
                            egui::RichText::new(path.display().to_string()).weak().small(),
                        );
                    }
                });
                if self.settings_env_override {
                    ui.label(
                        egui::RichText::new(
                            "MCP_GATEWAY_MANAGEMENT_URL / MCP_GATEWAY_ADMIN_TOKEN override the settings file at startup.",
                        )
                        .weak()
                        .small(),
                    );
                }
            });
        if do_connect {
            self.connect();
        }
        if do_save {
            self.save_settings();
        }
        if let Some(warning) = &self.settings_warning {
            ui.colored_label(error_color(), warning);
        }

        ui.horizontal(|ui| {
            if ui
                .add_enabled(self.session.is_some(), egui::Button::new("Refresh"))
                .clicked()
            {
                self.send(Command::Refresh);
            }
            if ui
                .add_enabled(self.session.is_some(), egui::Button::new("Reload config"))
                .clicked()
            {
                self.send(Command::Reload);
            }
            if let Some(notice) = &self.notice {
                ui.separator();
                ui.label(notice);
            }
        });
        if let Some(err) = &self.poll_error {
            ui.colored_label(error_color(), format!("status: {err}"));
        }
        if let Some(err) = &self.action_error {
            ui.colored_label(error_color(), err);
        }
        ui.separator();

        if let Some(status) = &self.latest {
            ui.horizontal(|ui| {
                ui.label(format!("config_rev {}", status.config_rev));
                if status.restart_required {
                    ui.colored_label(
                        warn_color(),
                        "restart required for non-upstream changes",
                    );
                }
            });
            if let Some(err) = &status.reload_error {
                ui.colored_label(error_color(), format!("reload error: {err}"));
            }
        }

        ui.horizontal(|ui| {
            for (tab, label) in [
                (Tab::Status, "Status"),
                (Tab::Upstreams, "Upstreams"),
                (Tab::Config, "Config"),
            ] {
                if ui.selectable_label(self.tab == tab, label).clicked() {
                    self.tab = tab;
                    match tab {
                        Tab::Upstreams => self.send(Command::LoadUpstreams),
                        Tab::Config => self.send(Command::LoadConfig),
                        Tab::Status => {}
                    }
                }
            }
        });
        ui.separator();

        match self.tab {
            Tab::Status => self.draw_status(ui),
            Tab::Upstreams => self.draw_upstreams(ui),
            Tab::Config => self.draw_config(ui),
        }
    }

    fn draw_status(&self, ui: &mut egui::Ui) {
        let Some(status) = &self.latest else {
            ui.label("Waiting for status...");
            return;
        };
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("upstream-status")
                .striped(true)
                .num_columns(7)
                .spacing([16.0, 6.0])
                .show(ui, |ui| {
                    for header in [
                        "name", "transport", "state", "tools", "latency", "last ok", "last error",
                    ] {
                        ui.strong(header);
                    }
                    ui.end_row();
                    for server in &status.servers {
                        ui.label(&server.name);
                        ui.label(&server.transport);
                        ui.colored_label(state_color(server.state), server.state.as_str());
                        ui.label(server.tools.to_string());
                        ui.label(match server.latency_ms {
                            Some(ms) => format!("{ms} ms"),
                            None => "-".into(),
                        });
                        ui.label(server.last_ok.as_deref().unwrap_or("-"));
                        ui.label(
                            server
                                .last_error
                                .as_deref()
                                .map(|s| truncate(s, 90))
                                .unwrap_or_else(|| "-".into()),
                        );
                        ui.end_row();
                    }
                });
        });
    }

    fn draw_upstreams(&mut self, ui: &mut egui::Ui) {
        let selected = self.upstream_selected.clone();
        let mut select_item: Option<(String, Value)> = None;
        if let Some(list) = &self.upstreams {
            egui::ScrollArea::vertical()
                .max_height(220.0)
                .show(ui, |ui| {
                    egui::Grid::new("upstreams-list")
                        .striped(true)
                        .num_columns(4)
                        .spacing([16.0, 6.0])
                        .show(ui, |ui| {
                            for header in ["name", "transport", "state", "tools"] {
                                ui.strong(header);
                            }
                            ui.end_row();
                            for item in &list.upstreams {
                                let is_selected = selected.as_deref() == Some(item.name.as_str());
                                if ui.selectable_label(is_selected, &item.name).clicked() {
                                    select_item = Some((item.name.clone(), item.config.clone()));
                                }
                                ui.label(&item.status.transport);
                                ui.colored_label(
                                    state_color(item.status.state),
                                    item.status.state.as_str(),
                                );
                                ui.label(item.status.tools.to_string());
                                ui.end_row();
                            }
                        });
                });
        } else {
            ui.label("Loading upstreams...");
        }
        if let Some((name, config)) = select_item {
            self.upstream_selected = Some(name.clone());
            self.upstream_name = name;
            self.upstream_editor = pretty_json(&config);
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("Name");
            ui.add(
                egui::TextEdit::singleline(&mut self.upstream_name)
                    .desired_width(240.0),
            );
        });
        ui.label("Upstream config (JSON)");
        ui.add(
            egui::TextEdit::multiline(&mut self.upstream_editor)
                .code_editor()
                .desired_rows(12)
                .desired_width(f32::INFINITY),
        );
        let mut do_new = false;
        let mut do_save = false;
        let mut do_delete = false;
        let mut do_probe = false;
        let mut do_reload = false;
        ui.horizontal(|ui| {
            if ui.button("New").clicked() {
                do_new = true;
            }
            if ui.button("Save upstream").clicked() {
                do_save = true;
            }
            if ui.button("Delete").clicked() {
                do_delete = true;
            }
            if ui.button("Probe").clicked() {
                do_probe = true;
            }
            if ui.button("Reload list").clicked() {
                do_reload = true;
            }
        });
        if do_new {
            self.upstream_selected = None;
            self.upstream_name.clear();
            self.upstream_editor = NEW_UPSTREAM_TEMPLATE.to_string();
        }
        if do_reload {
            self.send(Command::LoadUpstreams);
        }
        if do_save {
            let name = self.upstream_name.trim().to_string();
            if name.is_empty() {
                self.action_error = Some("upstream name is required".into());
            } else {
                match parse_json_object(&self.upstream_editor) {
                    Ok(config) => {
                        self.action_error = None;
                        self.send(Command::PutUpstream {
                            name,
                            config,
                            if_match: self.current_rev(),
                        });
                    }
                    Err(err) => self.action_error = Some(err),
                }
            }
        }
        if do_delete {
            if let Some(name) = self.upstream_selected.clone() {
                self.send(Command::DeleteUpstream {
                    name,
                    if_match: self.current_rev(),
                });
            } else {
                self.action_error = Some("select an upstream to delete".into());
            }
        }
        if do_probe {
            if let Some(name) = self.upstream_selected.clone() {
                self.send(Command::Probe(name));
            } else {
                self.action_error = Some("select an upstream to probe".into());
            }
        }
    }

    fn draw_config(&mut self, ui: &mut egui::Ui) {
        if let Some(cfg) = &self.config {
            ui.label(format!(
                "raw config rev {}{}",
                cfg.state.config_rev,
                if cfg.state.restart_required {
                    " (restart required)"
                } else {
                    ""
                }
            ));
            if let Some(err) = &cfg.state.reload_error {
                ui.colored_label(error_color(), format!("reload error: {err}"));
            }
        } else {
            ui.label("Config not loaded yet.");
        }
        let mut do_load = false;
        let mut do_save = false;
        let mut do_reload = false;
        ui.horizontal(|ui| {
            if ui.button("Load config").clicked() {
                do_load = true;
            }
            if ui.button("Save config").clicked() {
                do_save = true;
            }
            if ui.button("Reload from disk").clicked() {
                do_reload = true;
            }
        });
        if do_load {
            self.send(Command::LoadConfig);
        }
        if do_reload {
            self.send(Command::Reload);
        }
        if do_save {
            match parse_json_object(&self.config_editor) {
                Ok(config) => {
                    self.action_error = None;
                    self.send(Command::SaveConfig {
                        config,
                        if_match: self.config.as_ref().map(|c| c.state.config_rev),
                    });
                }
                Err(err) => self.action_error = Some(err),
            }
        }
        ui.add(
            egui::TextEdit::multiline(&mut self.config_editor)
                .code_editor()
                .desired_rows(18)
                .desired_width(f32::INFINITY),
        );
    }
}

fn state_color(state: ServerState) -> egui::Color32 {
    match state {
        ServerState::Up => egui::Color32::from_rgb(126, 226, 168),
        ServerState::Idle => egui::Color32::from_rgb(139, 148, 158),
        ServerState::Down => egui::Color32::from_rgb(240, 138, 138),
        ServerState::Unknown => egui::Color32::from_rgb(139, 148, 158),
    }
}

fn error_color() -> egui::Color32 {
    egui::Color32::from_rgb(240, 138, 138)
}

fn warn_color() -> egui::Color32 {
    egui::Color32::from_rgb(251, 191, 36)
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn pretty_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn parse_json_object(text: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(text).map_err(|err| format!("invalid JSON: {err}"))?;
    if !value.is_object() {
        return Err("expected a JSON object".to_string());
    }
    Ok(value)
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_updates();
        egui::CentralPanel::default().show(ctx, |ui| self.ui(ui));
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

fn spawn_event_thread(
    url: String,
    token: String,
    tx: Sender<Update>,
    stop: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let Ok(client) = gateway_api::Client::new(&url, token.clone()) else {
                break;
            };
            if let Ok(mut stream) =
                client.events_with_read_timeout(Duration::from_millis(250))
            {
                loop {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    match stream.poll() {
                        Ok(EventPoll::Event(event)) => {
                            if tx.send(Update::Event(event)).is_err() {
                                return;
                            }
                        }
                        Ok(EventPoll::Timeout) => continue,
                        Ok(EventPoll::Closed) => break,
                        Err(_) => break,
                    }
                }
            }
            for _ in 0..20 {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    });
}

fn worker(client: gateway_api::Client, cmd_rx: Receiver<Command>, upd_tx: Sender<Update>, stop: Arc<AtomicBool>) {
    let send = |update: Update| -> bool {
        if stop.load(Ordering::SeqCst) {
            false
        } else {
            upd_tx.send(update).is_ok()
        }
    };
    let send_status = |tx: &Sender<Update>| {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let _ = tx.send(Update::Status(client.status().map_err(|e| e.to_string())));
    };
    let mut force = true;
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if force {
            force = false;
            send_status(&upd_tx);
        }
        match cmd_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Command::Refresh) => send_status(&upd_tx),
            Ok(Command::Reload) => {
                let res = client.reload().map_err(|e| e.to_string());
                let _ = send(Update::Reloaded(res));
                force = true;
            }
            Ok(Command::LoadConfig) => {
                let _ = send(Update::Config(
                    client.config().map_err(|e| e.to_string()),
                ));
            }
            Ok(Command::SaveConfig { config, if_match }) => {
                let res = client
                    .replace_config(&config, if_match)
                    .map_err(|e| e.to_string());
                let _ = send(Update::ConfigSaved(res));
                force = true;
            }
            Ok(Command::LoadUpstreams) => {
                let _ = send(Update::Upstreams(
                    client.upstreams().map_err(|e| e.to_string()),
                ));
            }
            Ok(Command::Probe(name)) => {
                let _ = send(Update::Probed(
                    client.probe(&name).map_err(|e| e.to_string()),
                ));
            }
            Ok(Command::PutUpstream {
                name,
                config,
                if_match,
            }) => {
                let res = client
                    .put_upstream(&name, &config, if_match)
                    .map_err(|e| e.to_string());
                let _ = send(Update::UpstreamSaved(res));
                force = true;
            }
            Ok(Command::DeleteUpstream { name, if_match }) => {
                let res = client
                    .delete_upstream(&name, if_match)
                    .map_err(|e| e.to_string());
                let _ = send(Update::UpstreamDeleted(res));
                force = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => force = true,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    stop.store(true, Ordering::SeqCst);
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1080.0, 720.0]),
        ..Default::default()
    };
    eframe::run_native(
        "mcp-gateway",
        options,
        Box::new(|_cc| Ok(Box::new(App::new()))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_json_object_rejects_non_objects() {
        assert!(parse_json_object(r#"{"transport":"http","url":"http://h"}"#).is_ok());
        assert!(parse_json_object("[]").unwrap_err().contains("object"));
        assert!(parse_json_object("{bad").unwrap_err().contains("invalid JSON"));
    }

    #[test]
    fn pretty_json_round_trips() {
        let value = serde_json::json!({"b": 1, "a": [true, null]});
        let pretty = pretty_json(&value);
        assert!(pretty.contains('\n'));
        assert_eq!(parse_json_object(&pretty).unwrap(), value);
    }

    #[test]
    fn truncate_adds_ellipsis_only_when_needed() {
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcd", 3), "abc…");
    }
}
