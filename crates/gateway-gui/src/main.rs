use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread;
use std::time::Duration;

use eframe::egui;
use gateway_api::{Client, ServerState, StatusResponse};

const DEFAULT_URL: &str = "http://127.0.0.1:8931";

enum Command {
    Refresh,
    Reload,
}

enum Update {
    Status(Result<StatusResponse, String>),
    Reloaded(Result<(), String>),
}

struct App {
    url: String,
    start_error: Option<String>,
    latest: Option<StatusResponse>,
    poll_error: Option<String>,
    notice: Option<String>,
    cmd_tx: Option<Sender<Command>>,
    upd_rx: Receiver<Update>,
}

impl App {
    fn new() -> Self {
        let url = std::env::var("MCP_GATEWAY_MANAGEMENT_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_URL.to_string());
        let token = std::env::var("MCP_GATEWAY_ADMIN_TOKEN").unwrap_or_default();
        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();
        let (upd_tx, upd_rx) = mpsc::channel::<Update>();

        match Client::new(&url, token) {
            Ok(client) => {
                thread::spawn(move || worker(client, cmd_rx, upd_tx));
                Self {
                    url,
                    start_error: None,
                    latest: None,
                    poll_error: None,
                    notice: None,
                    cmd_tx: Some(cmd_tx),
                    upd_rx,
                }
            }
            Err(err) => Self {
                url,
                start_error: Some(err.to_string()),
                latest: None,
                poll_error: None,
                notice: None,
                cmd_tx: None,
                upd_rx,
            },
        }
    }

    fn send(&self, cmd: Command) {
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(cmd);
        }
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
                Ok(Update::Reloaded(Ok(()))) => {
                    self.notice = Some("config reload requested".into());
                }
                Ok(Update::Reloaded(Err(err))) => {
                    self.notice = Some(format!("reload: {err}"));
                }
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("mcp-gateway");
            ui.label(egui::RichText::new(&self.url).weak());
        });
        if let Some(err) = &self.start_error {
            ui.add_space(8.0);
            ui.colored_label(egui::Color32::from_rgb(240, 138, 138), err);
            ui.label("Set MCP_GATEWAY_ADMIN_TOKEN (management token) and restart the GUI.");
            return;
        }
        ui.horizontal(|ui| {
            if ui.button("Refresh").clicked() {
                self.send(Command::Refresh);
            }
            if ui.button("Reload config").clicked() {
                self.send(Command::Reload);
            }
            if let Some(notice) = &self.notice {
                ui.separator();
                ui.label(notice);
            }
        });
        if let Some(err) = &self.poll_error {
            ui.colored_label(egui::Color32::from_rgb(240, 138, 138), format!("status: {err}"));
        }
        ui.separator();

        let Some(status) = &self.latest else {
            ui.label("Waiting for status...");
            return;
        };

        ui.horizontal(|ui| {
            ui.label(format!("config_rev {}", status.config_rev));
            if status.restart_required {
                ui.colored_label(
                    egui::Color32::from_rgb(251, 191, 36),
                    "restart required for non-upstream changes",
                );
            }
        });
        if let Some(err) = &status.reload_error {
            ui.colored_label(egui::Color32::from_rgb(240, 138, 138), format!("reload error: {err}"));
        }
        ui.add_space(6.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("upstreams")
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
}

fn state_color(state: ServerState) -> egui::Color32 {
    match state {
        ServerState::Up => egui::Color32::from_rgb(126, 226, 168),
        ServerState::Idle => egui::Color32::from_rgb(139, 148, 158),
        ServerState::Down => egui::Color32::from_rgb(240, 138, 138),
        ServerState::Unknown => egui::Color32::from_rgb(139, 148, 158),
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_updates();
        egui::CentralPanel::default().show(ctx, |ui| self.draw(ui));
        // Keep the UI cheap while still showing status changes promptly.
        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

fn worker(client: Client, cmd_rx: Receiver<Command>, upd_tx: Sender<Update>) {
    let mut force = false;
    loop {
        if force {
            force = false;
            let _ = upd_tx.send(Update::Status(client.status().map_err(|e| e.to_string())));
        }
        match cmd_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Command::Refresh) => {
                let _ = upd_tx.send(Update::Status(client.status().map_err(|e| e.to_string())));
            }
            Ok(Command::Reload) => {
                let res = client.reload().map(|_| ()).map_err(|e| e.to_string());
                let _ = upd_tx.send(Update::Reloaded(res));
                force = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => force = true,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1080.0, 640.0]),
        ..Default::default()
    };
    eframe::run_native(
        "mcp-gateway",
        options,
        Box::new(|_cc| Ok(Box::new(App::new()))),
    )
}
