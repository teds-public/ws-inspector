//! Desktop window for ws-inspector: capture, proxy, rules and protobuf decoding in one egui app.

use std::collections::HashSet;
use std::fs::File;
use std::io::BufWriter;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eframe::egui::{self, Color32, RichText, Sense, Slider, TextEdit, Ui};
use egui_extras::{Column, TableBuilder};
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::{mpsc, oneshot};
use wsi_browser::{Browser, LaunchOptions};
use wsi_core::{
    Action, ConnState, Direction, EntryKind, Event, LogEntry, OPCODE_BINARY, OPCODE_TEXT, Pattern,
    Rule, Store, now_ms,
};
use wsi_netsim::{DirParams, NetConfig, NetControl, PRESETS, Proxy, TunnelSnapshot};

mod proto_ui;
mod theme;

pub use proto_ui::DetailView;
pub use theme::apply as apply_theme;

const MAX_DELAY_MS: u64 = 5_000;
const MAX_JITTER_MS: u64 = 2_000;
const MAX_LOSS_PCT: f64 = 50.0;
/// kbit/s; 0 is unlimited.
const RATE_STEPS: [u64; 14] = [
    0, 64, 128, 256, 512, 750, 1_000, 1_600, 3_000, 5_000, 9_000, 20_000, 50_000, 100_000,
];
const DETAIL_TEXT_LIMIT: usize = 64 * 1024;
const DETAIL_HEX_LIMIT: usize = 4 * 1024;
const ROW_HEIGHT: f32 = 20.0;

const UP_COLOR: Color32 = Color32::from_rgb(110, 160, 255);
const DOWN_COLOR: Color32 = Color32::from_rgb(90, 205, 140);
const FAULT_COLOR: Color32 = Color32::from_rgb(242, 185, 80);
const ERROR_COLOR: Color32 = Color32::from_rgb(240, 100, 105);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Traffic,
    Network,
    Rules,
    Protobuf,
}

enum BrowserState {
    Stopped,
    Launching(oneshot::Receiver<Result<Browser>>),
    Running(Box<Browser>),
    Failed(String),
}

pub struct Gui {
    rt: Handle,
    net: Arc<NetControl>,
    proxy: Proxy,
    launch_opts: LaunchOptions,
    browser: BrowserState,
    events_tx: mpsc::UnboundedSender<Event>,
    events_rx: mpsc::UnboundedReceiver<Event>,
    store: Store,
    rules: Vec<Rule>,
    next_rule_id: u64,
    selected_rule: Option<usize>,
    /// Rule being edited; it takes effect only when saved.
    draft: Option<Rule>,
    tab: Tab,
    conn: Option<usize>,
    dir: Option<Direction>,
    filter: String,
    follow: bool,
    keep_closed: bool,
    /// Closed sockets cleared from the list; they reappear only if they reopen.
    cleared: HashSet<usize>,
    selected_entry: Option<usize>,
    stall_secs: u64,
    hosts_text: String,
    status: String,
    started_ms: f64,
    export_dir: PathBuf,
    proto: proto_ui::ProtoUi,
}

impl Gui {
    /// Starts the proxy on `rt`; `launch_opts.proxy` is set to it.
    pub fn new(rt: Handle, mut launch_opts: LaunchOptions, export_dir: PathBuf) -> Result<Gui> {
        let net = NetControl::new();
        let proxy = rt.block_on(Proxy::start(net.clone()))?;
        launch_opts.proxy = Some(proxy.addr());
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        Ok(Gui {
            rt,
            net,
            proxy,
            launch_opts,
            browser: BrowserState::Stopped,
            events_tx,
            events_rx,
            store: Store::default(),
            rules: Vec::new(),
            next_rule_id: 1,
            selected_rule: None,
            draft: None,
            tab: Tab::Traffic,
            conn: None,
            dir: None,
            filter: String::new(),
            follow: true,
            keep_closed: false,
            cleared: HashSet::new(),
            selected_entry: None,
            stall_secs: 5,
            hosts_text: String::new(),
            status: "Click \"Open browser\", then browse in the window that opens.".into(),
            started_ms: now_ms(),
            export_dir,
            proto: proto_ui::ProtoUi::default(),
        })
    }

    pub fn net(&self) -> &Arc<NetControl> {
        &self.net
    }

    pub fn proxy_addr(&self) -> SocketAddr {
        self.proxy.addr()
    }

    pub fn browser(&self) -> Option<&Browser> {
        match &self.browser {
            BrowserState::Running(b) => Some(b),
            _ => None,
        }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    pub fn status(&self) -> &str {
        &self.status
    }

    pub fn tab(&self) -> Tab {
        self.tab
    }

    /// The socket the traffic view is limited to, if any.
    pub fn selected_connection(&self) -> Option<usize> {
        self.conn
    }

    /// The rule open in the editor, not yet saved.
    pub fn draft(&self) -> Option<&Rule> {
        self.draft.as_ref()
    }

    /// Adds a capture event to the log, as the browser's capture loop does.
    pub fn apply(&mut self, event: Event) {
        self.store.apply(event);
    }

    /// Closes the browser by PID and releases the proxy port. Call from outside the runtime.
    pub fn shutdown(&mut self) {
        if let BrowserState::Running(browser) =
            std::mem::replace(&mut self.browser, BrowserState::Stopped)
        {
            self.rt.block_on(browser.shutdown());
        }
        self.rt.block_on(self.proxy.shutdown());
    }

    pub fn open_browser(&mut self, ctx: &egui::Context) {
        if matches!(
            self.browser,
            BrowserState::Launching(_) | BrowserState::Running(_)
        ) {
            return;
        }
        let opts = self.launch_opts.clone();
        let (done, result) = oneshot::channel();
        let events = self.events_tx.clone();
        let rules = self.rules.clone();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let launched = Browser::launch(&opts, events, rules).await;
            // If the window is gone, dropping the Browser here kills the process.
            done.send(launched).ok();
            ctx.request_repaint();
        });
        self.browser = BrowserState::Launching(result);
        self.status = "Starting the browser…".into();
    }

    pub fn show(&mut self, ui: &mut Ui) {
        self.poll();
        egui::Panel::top("toolbar")
            .frame(theme::bar_frame(egui::Margin::symmetric(12, 8)))
            .show(ui, |ui| self.toolbar(ui));
        egui::Panel::bottom("status_bar")
            .frame(theme::bar_frame(egui::Margin::symmetric(12, 4)))
            .show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("connections")
            .resizable(true)
            .default_size(320.0)
            .frame(theme::side_frame())
            .show(ui, |ui| self.connections(ui));
        egui::CentralPanel::default()
            .frame(theme::central_frame())
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().button_padding = egui::vec2(14.0, 6.0);
                    ui.selectable_value(&mut self.tab, Tab::Traffic, "Traffic");
                    ui.selectable_value(&mut self.tab, Tab::Network, "Network");
                    if self.net.config().enabled || self.net.stall_remaining().is_some() {
                        ui.label(RichText::new("impaired").small().color(FAULT_COLOR));
                    }
                    ui.selectable_value(&mut self.tab, Tab::Rules, "Message rules");
                    let active = self.rules.iter().filter(|r| r.enabled).count();
                    if active > 0 {
                        ui.label(
                            RichText::new(format!("{active} on"))
                                .small()
                                .color(FAULT_COLOR),
                        );
                    }
                    ui.selectable_value(&mut self.tab, Tab::Protobuf, "Decoders");
                    let types = self.proto.edited().schemas.types().len();
                    if types > 0 {
                        ui.label(RichText::new(format!("{types} types")).small().weak());
                    }
                });
                ui.add_space(4.0);
                ui.separator();
                ui.add_space(4.0);
                match self.tab {
                    Tab::Traffic => self.traffic(ui),
                    Tab::Network => self.network(ui),
                    Tab::Rules => self.rules_tab(ui),
                    Tab::Protobuf => self.protobuf_tab(ui),
                }
            });
        // Capture events arrive on a channel; poll for them a few times a second.
        ui.ctx().request_repaint_after(Duration::from_millis(200));
    }

    fn poll(&mut self) {
        while let Ok(event) = self.events_rx.try_recv() {
            self.apply(event);
        }
        let launched = match &mut self.browser {
            BrowserState::Launching(result) => match result.try_recv() {
                Ok(launched) => Some(launched),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Closed) => Some(Err(anyhow::anyhow!("launch task stopped"))),
            },
            _ => None,
        };
        match launched {
            Some(Ok(browser)) => {
                // Rules may have changed while the browser was starting.
                browser.set_rules(self.rules.clone());
                self.status = format!("Browser started (pid {}).", browser.pid());
                self.browser = BrowserState::Running(Box::new(browser));
            }
            Some(Err(e)) => {
                self.status = format!("Browser failed to start: {e:#}");
                self.browser = BrowserState::Failed(format!("{e:#}"));
            }
            None => {}
        }
        if let BrowserState::Running(browser) = &mut self.browser
            && browser.has_exited()
        {
            self.browser = BrowserState::Stopped;
            self.status =
                "The browser was closed. Click \"Open browser\" to start it again.".into();
        }
    }

    fn toolbar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("WS Inspector")
                    .size(16.0)
                    .strong()
                    .color(theme::TEXT),
            );
            ui.add_space(12.0);
            let idle = matches!(
                self.browser,
                BrowserState::Stopped | BrowserState::Failed(_)
            );
            if ui
                .add_enabled(
                    idle,
                    egui::Button::new(RichText::new("Open browser").color(Color32::WHITE))
                        .fill(theme::ACCENT_FILL),
                )
                .on_hover_text(
                    "Starts a separate Chrome or Edge window whose WebSockets are captured",
                )
                .clicked()
            {
                let ctx = ui.ctx().clone();
                self.open_browser(&ctx);
            }
            let (text, color) = match &self.browser {
                BrowserState::Stopped => ("Browser closed".to_string(), Color32::GRAY),
                BrowserState::Launching(_) => ("Starting…".to_string(), FAULT_COLOR),
                BrowserState::Running(b) => {
                    (format!("Browser running (pid {})", b.pid()), DOWN_COLOR)
                }
                BrowserState::Failed(e) => (format!("Failed: {e}"), ERROR_COLOR),
            };
            status_dot(ui, color);
            ui.label(RichText::new(text).color(color));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Clear log").clicked() {
                    self.store.clear();
                    self.cleared.clear();
                    self.conn = None;
                    self.selected_entry = None;
                    self.follow = true;
                    self.status = "Log cleared.".into();
                }
                if ui.button("Export JSON").clicked() {
                    self.export();
                }
            });
        });
    }

    fn status_bar(&self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(&self.status);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let active = self.rules.iter().filter(|r| r.enabled).count();
                ui.label(format!("Rules {active}/{}", self.rules.len()));
                ui.separator();
                let cfg = self.net.config();
                let net = if cfg.enabled {
                    RichText::new(format!(
                        "Network: up {} / down {}",
                        summary(&cfg.up),
                        summary(&cfg.down)
                    ))
                    .color(FAULT_COLOR)
                } else {
                    RichText::new("Network: normal")
                };
                ui.label(net);
                if let Some(left) = self.net.stall_remaining() {
                    ui.label(
                        RichText::new(format!("STALLED {:.1} s", left.as_secs_f64()))
                            .color(ERROR_COLOR),
                    );
                }
                ui.separator();
                ui.label(format!(
                    "Proxy {} ({} connections)",
                    self.proxy.addr(),
                    self.net.tunnels().len()
                ));
            });
        });
    }

    fn seconds(&self, at: Option<f64>) -> String {
        at.map_or_else(
            || "-".into(),
            |t| format!("{:.3}", (t - self.started_ms) / 1000.0),
        )
    }

    fn is_live(state: ConnState) -> bool {
        matches!(state, ConnState::Connecting | ConnState::Open)
    }

    /// A reload or reconnect replaces the selected socket with a new one to the same
    /// URL; keep watching that one instead of the closed socket.
    fn follow_replacement(&mut self) {
        let conns = self.store.connections();
        let Some(selected) = self.conn.and_then(|id| conns.get(id)) else {
            return;
        };
        if Self::is_live(selected.state) {
            return;
        }
        if let Some(next) = conns
            .iter()
            .rev()
            .find(|c| c.id != selected.id && c.url == selected.url && Self::is_live(c.state))
        {
            self.conn = Some(next.id);
            self.selected_entry = None;
            self.follow = true;
        }
    }

    fn connections(&mut self, ui: &mut Ui) {
        // With closed sockets kept, the user may pick one on purpose; do not pull them away.
        if !self.keep_closed {
            self.follow_replacement();
        }
        let conns = self.store.connections();
        self.cleared
            .retain(|&id| conns.get(id).is_some_and(|c| !Self::is_live(c.state)));
        let live = conns.iter().filter(|c| Self::is_live(c.state)).count();
        ui.label(
            RichText::new(format!("Live sockets ({live})"))
                .size(15.0)
                .strong()
                .color(theme::TEXT),
        );
        let closed: Vec<usize> = conns
            .iter()
            .filter(|c| {
                !Self::is_live(c.state)
                    && ((self.keep_closed && !self.cleared.contains(&c.id))
                        || self.conn == Some(c.id))
            })
            .map(|c| c.id)
            .collect();
        let mut clear_closed = false;
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.keep_closed, "Keep disconnected sockets")
                .on_hover_text("Unchecked: closed sockets leave the list. Their messages stay under All traffic either way.");
            clear_closed = ui
                .add_enabled(!closed.is_empty(), egui::Button::new("Clear disconnected"))
                .on_hover_text("Removes closed sockets from the list. Their messages stay under All traffic.")
                .clicked();
        });
        ui.weak(if self.keep_closed {
            "WebSockets seen in the browser, including closed ones."
        } else {
            "WebSockets open in the browser right now. Closed ones leave the list; their messages stay under All traffic."
        });
        ui.separator();
        let mut pick = None;
        let width = ui.available_width();
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                let all = format!("All traffic ({} messages)", self.store.entries().len());
                let button = egui::Button::selectable(self.conn.is_none(), all)
                    .min_size(egui::vec2(width - 8.0, 24.0));
                if ui.add(button).clicked() {
                    pick = Some(None);
                }
                // The selected socket stays visible after it closes, until another is picked.
                let shown = conns
                    .iter()
                    .filter(|c| {
                        Self::is_live(c.state)
                            || (self.keep_closed && !self.cleared.contains(&c.id))
                            || self.conn == Some(c.id)
                    });
                let mut any = false;
                for c in shown {
                    any = true;
                    ui.add_space(6.0);
                    let button = egui::Button::selectable(self.conn == Some(c.id), c.url.as_str())
                        .truncate()
                        .min_size(egui::vec2(width - 8.0, 24.0));
                    if ui.add(button).on_hover_text(&c.url).clicked() {
                        pick = Some(Some(c.id));
                    }
                    let (state, color) = match c.state {
                        ConnState::Connecting => ("connecting", FAULT_COLOR),
                        ConnState::Open => ("open", DOWN_COLOR),
                        ConnState::Closed => ("closed", Color32::GRAY),
                        ConnState::Error => ("failed", ERROR_COLOR),
                    };
                    ui.horizontal(|ui| {
                        ui.add_space(6.0);
                        status_dot(ui, color);
                        ui.label(RichText::new(state).color(color).small());
                        if let Some(decoder) = self.proto.socket_decoder(c) {
                            ui.label(RichText::new(decoder).small().color(UP_COLOR));
                        }
                        ui.label(
                            RichText::new(format!(
                                "{} messages · opened at {} s",
                                c.messages,
                                self.seconds(c.opened_at.or(Some(c.created_at)))
                            ))
                            .small()
                            .weak(),
                        );
                    });
                }
                if !any {
                    ui.add_space(12.0);
                    ui.weak(match self.browser {
                        BrowserState::Running(_) => "No WebSocket is open yet. Open a page that uses one in the browser window.",
                        _ => "Open the browser to start capturing.",
                    });
                }
            });
        if clear_closed {
            if self.conn.is_some_and(|id| closed.contains(&id)) {
                pick = Some(None);
            }
            self.cleared.extend(closed);
        }
        if let Some(conn) = pick {
            self.conn = conn;
            self.selected_entry = None;
            self.follow = true;
        }
    }

    /// Indices into the log that pass the connection, direction and text filters.
    pub fn visible_entries(&self) -> Vec<usize> {
        let conns = self.store.connections();
        let filter = self.filter.as_str();
        self.store
            .entries()
            .iter()
            .enumerate()
            .filter(|(_, e)| self.conn.is_none_or(|c| e.conn == Some(c)))
            .filter(|(_, e)| self.dir.is_none_or(|d| e.dir() == Some(d)))
            .filter(|(_, e)| {
                filter.is_empty()
                    || e.text().contains(filter)
                    || matches!(&e.kind, EntryKind::Fault { action, .. } if action.contains(filter))
                    || e.conn
                        .and_then(|c| conns.get(c))
                        .is_some_and(|c| c.url.contains(filter))
            })
            .map(|(i, _)| i)
            .collect()
    }

    fn traffic(&mut self, ui: &mut Ui) {
        if self.store.entries().is_empty() {
            self.getting_started(ui);
            return;
        }
        let visible = self.visible_entries();
        ui.horizontal(|ui| {
            let label = ui.label("Filter");
            ui.add(
                TextEdit::singleline(&mut self.filter)
                    .hint_text("text, URL or fault action")
                    .desired_width(220.0),
            )
            .labelled_by(label.id);
            if !self.filter.is_empty() && ui.small_button("Clear filter").clicked() {
                self.filter.clear();
            }
            ui.separator();
            ui.selectable_value(&mut self.dir, None, "Both ways");
            ui.selectable_value(
                &mut self.dir,
                Some(Direction::Up),
                RichText::new("Sent").color(UP_COLOR),
            )
            .on_hover_text("Browser to server");
            ui.selectable_value(
                &mut self.dir,
                Some(Direction::Down),
                RichText::new("Received").color(DOWN_COLOR),
            )
            .on_hover_text("Server to browser");
            ui.separator();
            ui.weak(format!(
                "{} of {} messages",
                visible.len(),
                self.store.entries().len()
            ));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.follow {
                    ui.weak("Following newest");
                } else if ui.button("Jump to newest").clicked() {
                    self.follow = true;
                }
            });
        });
        ui.add_space(4.0);

        if self.follow {
            self.selected_entry = visible.last().copied();
        }
        let selected = self.selected_entry.filter(|i| visible.contains(i));

        egui::Panel::bottom("message_detail")
            .resizable(true)
            .default_size(240.0)
            .show(ui, |ui| self.detail(ui, selected));

        if visible.is_empty() {
            ui.add_space(12.0);
            ui.weak("No message matches the current filter, direction and socket.");
            return;
        }
        let mut clicked = None;
        let store = &self.store;
        let proto = &mut self.proto;
        let evicted = store.evicted() as u64;
        let started = self.started_ms;
        TableBuilder::new(ui)
            .id_salt("messages")
            .striped(true)
            .sense(Sense::click())
            .stick_to_bottom(self.follow)
            .column(Column::exact(80.0))
            .column(Column::exact(70.0))
            .column(Column::exact(70.0))
            .column(Column::remainder().clip(true))
            .header(ROW_HEIGHT, |mut header| {
                for title in ["Time (s)", "Direction", "Bytes", "Content"] {
                    header.col(|ui| {
                        ui.strong(title);
                    });
                }
            })
            .body(|body| {
                body.rows(ROW_HEIGHT, visible.len(), |mut row| {
                    let index = visible[row.index()];
                    let entry = &store.entries()[index];
                    row.set_selected(selected == Some(index));
                    let mut cells = entry_cells(entry);
                    let conn = entry.conn.and_then(|c| store.connections().get(c));
                    if let Some(text) = proto.row_text(evicted + index as u64, entry, conn) {
                        cells.content = RichText::new(text).monospace();
                    }
                    // Selectable labels sense clicks themselves and swallow the row's selection click.
                    row.col(|ui| {
                        let time = format!("{:.3}", (entry.at - started) / 1000.0);
                        ui.add(egui::Label::new(time).selectable(false));
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(cells.direction).selectable(false));
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(cells.size).selectable(false));
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(cells.content).selectable(false).truncate());
                    });
                    if row.response().clicked() {
                        clicked = Some(index);
                    }
                });
            });
        if let Some(index) = clicked {
            self.selected_entry = Some(index);
            self.follow = false;
        }
    }

    fn getting_started(&mut self, ui: &mut Ui) {
        ui.add_space(24.0);
        ui.vertical_centered(|ui| {
            ui.heading("No WebSocket traffic yet");
            ui.add_space(12.0);
            let step = |ui: &mut Ui, done: bool, text: &str| {
                let text = RichText::new(text);
                ui.label(if done { text.color(DOWN_COLOR) } else { text });
            };
            let running = matches!(self.browser, BrowserState::Running(_));
            step(ui, running, "1. Open the browser (button above).");
            step(
                ui,
                false,
                "2. In that browser window, open the page you want to inspect.",
            );
            step(
                ui,
                false,
                "3. Its WebSockets appear on the left and their messages here.",
            );
            ui.add_space(12.0);
            ui.weak(
                "The browser uses its own profile, so you are not signed in to anything there.",
            );
        });
    }

    fn detail(&mut self, ui: &mut Ui, selected: Option<usize>) {
        ui.add_space(4.0);
        let Some(entry) = selected.and_then(|i| self.store.entries().get(i)) else {
            ui.weak("Click a message to see its full content.");
            return;
        };
        let url = entry
            .conn
            .and_then(|c| self.store.connections().get(c))
            .map(|c| c.url.clone())
            .unwrap_or_default();
        let dir = entry.dir();
        let binary = proto_ui::binary_frame(entry);
        let conn_key = proto_ui::ConnKey::new(
            entry.conn,
            entry.conn.and_then(|c| self.store.connections().get(c)),
        );
        let (body, message_id, formatted) = if binary.is_some() {
            (String::new(), None, false)
        } else {
            detail_text(entry)
        };
        let raw_text = entry.text().to_string();
        let mut copy = false;
        let mut make_rule = false;
        ui.horizontal(|ui| {
            let mut info = format!("t={} s", self.seconds(Some(entry.at)));
            if let Some(d) = dir {
                info.push_str(&format!(" · {}", d.label()));
            }
            if let Some(id) = &message_id {
                info.push_str(&format!(" · message id {id}"));
            }
            if formatted {
                info.push_str(" · JSON shown formatted");
            }
            ui.weak(info);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                make_rule = ui
                    .add_enabled(
                        dir.is_some(),
                        egui::Button::new("Make rule for messages like this"),
                    )
                    .on_hover_text("Opens a new rule for this socket's URL and direction")
                    .clicked();
                copy = ui.button("Copy").clicked();
            });
        });
        if !url.is_empty() {
            ui.add(egui::Label::new(RichText::new(&url).small().weak()).truncate());
        }
        let is_binary = binary.is_some();
        let body = match binary {
            Some((bytes, dir)) => self.proto_detail(ui, &bytes, dir, &conn_key),
            None => body,
        };
        if copy {
            // A binary frame copies what is shown (decoded JSON, wire or hex), not base64.
            let text = if is_binary { body.clone() } else { raw_text };
            ui.ctx().copy_text(text);
            self.status = "Message copied to the clipboard.".into();
        }
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.add(
                    TextEdit::multiline(&mut body.as_str())
                        .code_editor()
                        .desired_width(f32::INFINITY),
                );
            });
        if make_rule {
            let mut rule = Rule::new(self.next_rule_id);
            rule.url_contains = url;
            rule.direction = dir;
            self.draft = Some(rule);
            self.selected_rule = None;
            self.tab = Tab::Rules;
            self.status = "Choose what the rule does, then click Save rule.".into();
        }
    }

    fn network(&mut self, ui: &mut Ui) {
        let mut cfg = self.net.config();
        let before = cfg.clone();
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                ui.columns(2, |cols| {
                    self.impairment_section(&mut cols[0], &mut cfg);
                    self.outage_section(&mut cols[1]);
                });
                ui.add_space(8.0);
                values_section(ui, &mut cfg);
                ui.add_space(8.0);
                let tunnels = self.net.tunnels();
                ui.columns(2, |cols| {
                    self.hosts_section(&mut cols[0], &mut cfg, &tunnels);
                    tunnels_section(&mut cols[1], &tunnels);
                });
            });
        if cfg != before {
            self.net.set_config(cfg);
        }
    }

    fn impairment_section(&mut self, ui: &mut Ui, cfg: &mut NetConfig) {
        section(
            ui,
            "Impairment",
            "Slows traffic down. Changes apply at once to open connections; no reload needed.",
            |ui| {
                ui.checkbox(
                    &mut cfg.enabled,
                    "Impairment on (delay, jitter, bandwidth, loss)",
                );
                let idle = cfg.up == DirParams::default() && cfg.down == DirParams::default();
                let state = match (cfg.enabled, idle) {
                    (false, _) => RichText::new("Off: traffic passes unchanged.").weak(),
                    (true, true) => {
                        RichText::new("On, but every value is 0, so nothing changes yet.")
                            .color(FAULT_COLOR)
                    }
                    (true, false) => RichText::new(format!(
                        "Up {} · Down {}",
                        summary(&cfg.up),
                        summary(&cfg.down)
                    ))
                    .color(FAULT_COLOR),
                };
                ui.label(state);
                ui.add_space(6.0);
                ui.label("Presets (turn impairment on):");
                ui.horizontal_wrapped(|ui| {
                    for preset in &PRESETS {
                        let hover = format!(
                            "up {} / down {}",
                            summary(&preset.up),
                            summary(&preset.down)
                        );
                        if ui.button(preset.name).on_hover_text(hover).clicked() {
                            cfg.enabled = true;
                            cfg.up = preset.up;
                            cfg.down = preset.down;
                            self.status = format!("Preset applied: {}", preset.name);
                        }
                    }
                    if ui.button("Reset parameters").clicked() {
                        cfg.up = DirParams::default();
                        cfg.down = DirParams::default();
                    }
                });
            },
        );
    }

    fn outage_section(&mut self, ui: &mut Ui) {
        section(
            ui,
            "Outage",
            "Stall holds data without closing anything. Cut closes the connections so the page has to reconnect. Both work even when impairment is off.",
            |ui| {
                ui.add(Slider::new(&mut self.stall_secs, 1..=120).text("Stall length (s)"));
                ui.horizontal(|ui| {
                    if ui.button("Stall now").clicked() {
                        self.net.stall_for(Duration::from_secs(self.stall_secs));
                        self.status =
                            format!("Stalling targeted connections for {} s.", self.stall_secs);
                    }
                    if ui.button("Cut connections").clicked() {
                        self.net.cut();
                        self.status = "Cut targeted connections.".into();
                    }
                });
                match self.net.stall_remaining() {
                    Some(left) => ui.label(
                        RichText::new(format!("Stalled, {:.1} s left", left.as_secs_f64()))
                            .color(ERROR_COLOR),
                    ),
                    None => ui.weak("Not stalled."),
                };
            },
        );
    }

    fn hosts_section(&mut self, ui: &mut Ui, cfg: &mut NetConfig, tunnels: &[TunnelSnapshot]) {
        section(
            ui,
            "Target hosts",
            "Impairment, stall and cut apply only to these hosts; a host also matches its subdomains. Empty means every host.",
            |ui| {
                ui.horizontal(|ui| {
                    let label = ui.label("Hosts");
                    let edit = TextEdit::singleline(&mut self.hosts_text)
                        .hint_text("e.g. example.com, localhost:8080")
                        .desired_width(f32::INFINITY);
                    if ui.add(edit).labelled_by(label.id).changed() {
                        cfg.hosts = parse_hosts(&self.hosts_text);
                    }
                });
                let mut seen: Vec<&str> = tunnels.iter().map(|t| t.target.as_str()).collect();
                seen.sort_unstable();
                seen.dedup();
                seen.retain(|t| !cfg.hosts.iter().any(|h| h == t));
                if seen.is_empty() {
                    return;
                }
                ui.add_space(4.0);
                ui.weak("Add a host the browser is talking to:");
                ui.horizontal_wrapped(|ui| {
                    for target in seen {
                        if ui.small_button(target).clicked() {
                            cfg.hosts.push(target.to_string());
                            self.hosts_text = cfg.hosts.join(", ");
                        }
                    }
                });
            },
        );
    }

    fn rules_tab(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if ui.button("Add rule").clicked() {
                self.draft = Some(Rule::new(self.next_rule_id));
                self.selected_rule = None;
            }
            let can_delete = self.selected_rule.is_some_and(|i| i < self.rules.len());
            if ui
                .add_enabled(can_delete, egui::Button::new("Delete rule"))
                .clicked()
                && let Some(i) = self.selected_rule.take()
            {
                self.rules.remove(i);
                self.draft = None;
                self.push_rules();
            }
            ui.weak(
                "Rules run in order; the first that matches and wins its probability roll applies.",
            );
        });
        ui.add_space(4.0);

        let mut toggled = false;
        let mut pick = None;
        let selected = self.selected_rule;
        egui::Panel::bottom("rule_editor")
            .resizable(true)
            .default_size(280.0)
            .show(ui, |ui| self.rule_editor(ui));
        TableBuilder::new(ui)
            .id_salt("rules")
            .striped(true)
            .sense(Sense::click())
            .column(Column::exact(70.0))
            .column(Column::exact(40.0))
            .column(Column::exact(90.0))
            .column(Column::initial(200.0).clip(true))
            .column(Column::initial(200.0).clip(true))
            .column(Column::exact(80.0))
            .column(Column::remainder().clip(true))
            .header(ROW_HEIGHT, |mut header| {
                for title in [
                    "Enabled",
                    "Id",
                    "Direction",
                    "URL contains",
                    "Match",
                    "Probability",
                    "Action",
                ] {
                    header.col(|ui| {
                        ui.strong(title);
                    });
                }
            })
            .body(|mut body| {
                for (i, rule) in self.rules.iter_mut().enumerate() {
                    body.row(ROW_HEIGHT + 4.0, |mut row| {
                        row.set_selected(selected == Some(i));
                        row.col(|ui| {
                            let label = format!("Rule {} enabled", rule.id);
                            if ui
                                .checkbox(&mut rule.enabled, "")
                                .on_hover_text(&label)
                                .changed()
                            {
                                toggled = true;
                            }
                        });
                        row.col(|ui| {
                            ui.label(format!("#{}", rule.id));
                        });
                        row.col(|ui| {
                            ui.label(direction_label(rule.direction));
                        });
                        row.col(|ui| {
                            ui.label(if rule.url_contains.is_empty() {
                                "any URL"
                            } else {
                                &rule.url_contains
                            });
                        });
                        row.col(|ui| {
                            ui.label(match &rule.pattern {
                                None => "any content".to_string(),
                                Some(Pattern::Substring(s)) => format!("contains {s:?}"),
                                Some(Pattern::Regex(s)) => format!("regex /{s}/"),
                            });
                        });
                        row.col(|ui| {
                            ui.label(format!("{:.0} %", rule.probability * 100.0));
                        });
                        row.col(|ui| {
                            ui.label(rule.action.label());
                        });
                        if row.response().clicked() {
                            pick = Some(i);
                        }
                    });
                }
            });
        if toggled {
            self.push_rules();
        }
        if let Some(i) = pick {
            self.selected_rule = Some(i);
            self.draft = self.rules.get(i).cloned();
        }
    }

    fn rule_editor(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        let is_new = self
            .draft
            .as_ref()
            .is_some_and(|d| !self.rules.iter().any(|r| r.id == d.id));
        let Some(draft) = &mut self.draft else {
            ui.weak("Click a rule to edit it, or \"Add rule\".");
            return;
        };
        ui.strong(if is_new {
            "New rule".to_string()
        } else {
            format!("Edit rule #{}", draft.id)
        });
        egui::Grid::new("rule_form")
            .num_columns(2)
            .spacing([16.0, 8.0])
            .show(ui, |ui| {
                ui.label("URL contains");
                ui.add(TextEdit::singleline(&mut draft.url_contains).hint_text("any URL"));
                ui.end_row();

                let label = ui.label("Direction");
                egui::ComboBox::from_id_salt("rule_direction")
                    .selected_text(direction_label(draft.direction))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut draft.direction, None, "Both directions");
                        ui.selectable_value(
                            &mut draft.direction,
                            Some(Direction::Up),
                            "Upload only",
                        );
                        ui.selectable_value(
                            &mut draft.direction,
                            Some(Direction::Down),
                            "Download only",
                        );
                    })
                    .response
                    .labelled_by(label.id);
                ui.end_row();

                let label = ui.label("Match");
                let text = match &draft.pattern {
                    Some(Pattern::Substring(s) | Pattern::Regex(s)) => s.clone(),
                    None => String::new(),
                };
                let current = match &draft.pattern {
                    None => "Any content",
                    Some(Pattern::Substring(_)) => "Contains text",
                    Some(Pattern::Regex(_)) => "Regex (JavaScript)",
                };
                egui::ComboBox::from_id_salt("rule_match")
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(draft.pattern.is_none(), "Any content")
                            .clicked()
                        {
                            draft.pattern = None;
                        }
                        if ui
                            .selectable_label(
                                matches!(draft.pattern, Some(Pattern::Substring(_))),
                                "Contains text",
                            )
                            .clicked()
                        {
                            draft.pattern = Some(Pattern::Substring(text.clone()));
                        }
                        if ui
                            .selectable_label(
                                matches!(draft.pattern, Some(Pattern::Regex(_))),
                                "Regex (JavaScript)",
                            )
                            .clicked()
                        {
                            draft.pattern = Some(Pattern::Regex(text.clone()));
                        }
                    })
                    .response
                    .labelled_by(label.id);
                ui.end_row();

                if let Some(Pattern::Substring(s) | Pattern::Regex(s)) = &mut draft.pattern {
                    ui.label("Pattern");
                    ui.add(TextEdit::singleline(s).hint_text("text to look for"));
                    ui.end_row();
                }

                ui.label("Probability");
                let mut pct = draft.probability * 100.0;
                if ui
                    .add(
                        Slider::new(&mut pct, 0.0..=100.0)
                            .suffix(" %")
                            .text("Probability (%)"),
                    )
                    .changed()
                {
                    draft.probability = pct / 100.0;
                }
                ui.end_row();

                let label = ui.label("Action");
                let current = match draft.action {
                    Action::Drop => "Drop",
                    Action::Delay { .. } => "Delay",
                    Action::Duplicate => "Duplicate",
                    Action::Replace { .. } => "Replace text",
                };
                egui::ComboBox::from_id_salt("rule_action")
                    .selected_text(current)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_label(matches!(draft.action, Action::Drop), "Drop")
                            .clicked()
                        {
                            draft.action = Action::Drop;
                        }
                        if ui
                            .selectable_label(matches!(draft.action, Action::Delay { .. }), "Delay")
                            .clicked()
                            && !matches!(draft.action, Action::Delay { .. })
                        {
                            draft.action = Action::Delay { ms: 500 };
                        }
                        if ui
                            .selectable_label(
                                matches!(draft.action, Action::Duplicate),
                                "Duplicate",
                            )
                            .clicked()
                        {
                            draft.action = Action::Duplicate;
                        }
                        if ui
                            .selectable_label(
                                matches!(draft.action, Action::Replace { .. }),
                                "Replace text",
                            )
                            .clicked()
                            && !matches!(draft.action, Action::Replace { .. })
                        {
                            draft.action = Action::Replace {
                                with: String::new(),
                            };
                        }
                    })
                    .response
                    .labelled_by(label.id);
                ui.end_row();

                match &mut draft.action {
                    Action::Delay { ms } => {
                        ui.label("Delay");
                        ui.add(egui::DragValue::new(ms).range(0..=60_000).suffix(" ms"));
                        ui.end_row();
                    }
                    Action::Replace { with } => {
                        ui.label("Replace with");
                        ui.add(
                            TextEdit::singleline(with)
                                .hint_text("replaces the match, or the whole text message"),
                        );
                        ui.end_row();
                    }
                    Action::Drop | Action::Duplicate => {}
                }

                ui.label("Enabled");
                ui.checkbox(&mut draft.enabled, "Rule enabled");
                ui.end_row();
            });
        let mut save = false;
        let mut cancel = false;
        ui.horizontal(|ui| {
            save = ui.button("Save rule").clicked();
            cancel = ui.button("Cancel").clicked();
        });
        if save {
            self.save_draft();
        } else if cancel {
            self.draft = None;
            self.selected_rule = None;
        }
    }

    fn save_draft(&mut self) {
        let Some(mut rule) = self.draft.take() else {
            return;
        };
        if matches!(&rule.pattern, Some(Pattern::Substring(s) | Pattern::Regex(s)) if s.is_empty())
        {
            rule.pattern = None;
        }
        rule.url_contains = rule.url_contains.trim().to_string();
        rule.probability = rule.probability.clamp(0.0, 1.0);
        match self.rules.iter().position(|r| r.id == rule.id) {
            Some(i) => {
                self.rules[i] = rule;
                self.selected_rule = Some(i);
            }
            None => {
                self.next_rule_id = rule.id + 1;
                self.rules.push(rule);
                self.selected_rule = Some(self.rules.len() - 1);
            }
        }
        self.draft = self.selected_rule.and_then(|i| self.rules.get(i).cloned());
        self.push_rules();
        self.status = "Rule saved.".into();
    }

    fn push_rules(&self) {
        if let BrowserState::Running(browser) = &self.browser {
            browser.set_rules(self.rules.clone());
        }
    }

    fn export(&mut self) {
        let path = self
            .export_dir
            .join(format!("ws-inspector-{}.json", now_ms() as u64));
        let written = File::create(&path)
            .map_err(anyhow::Error::from)
            .and_then(|f| {
                let mut doc = self.store.export();
                wsi_proto::registry::annotate_export(&mut doc, &mut self.proto.registry);
                serde_json::to_writer_pretty(BufWriter::new(f), &doc).map_err(anyhow::Error::from)
            });
        self.status = match written {
            Ok(()) => format!(
                "Exported {} entries to {}",
                self.store.entries().len(),
                path.display()
            ),
            Err(e) => format!("Export failed: {e:#}"),
        };
    }
}

impl eframe::App for Gui {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.show(ui);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shutdown();
    }
}

/// A titled, framed block in the Network tab.
fn section(ui: &mut Ui, title: &str, hint: &str, add: impl FnOnce(&mut Ui)) {
    theme::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(title).size(16.0).strong().color(theme::TEXT));
        ui.weak(hint);
        ui.add_space(8.0);
        add(ui);
    });
}

/// A small filled circle that marks a state's colour next to its label.
fn status_dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

fn values_section(ui: &mut Ui, cfg: &mut NetConfig) {
    section(
        ui,
        "Custom values",
        "Set each direction on its own. Loss works like TCP: a lost chunk waits a retransmission delay (200 ms to 1 s) and later data waits behind it.",
        |ui| {
            egui::Grid::new("net_params")
                .num_columns(2)
                .spacing([40.0, 10.0])
                .show(ui, |ui| {
                    ui.label(RichText::new("Upload (browser to server)").color(UP_COLOR));
                    ui.label(RichText::new("Download (server to browser)").color(DOWN_COLOR));
                    ui.end_row();
                    let NetConfig { up, down, .. } = cfg;
                    ui.add(Slider::new(&mut up.delay_ms, 0..=MAX_DELAY_MS).text("Up delay (ms)"));
                    ui.add(
                        Slider::new(&mut down.delay_ms, 0..=MAX_DELAY_MS).text("Down delay (ms)"),
                    );
                    ui.end_row();
                    ui.add(
                        Slider::new(&mut up.jitter_ms, 0..=MAX_JITTER_MS).text("Up jitter (ms)"),
                    );
                    ui.add(
                        Slider::new(&mut down.jitter_ms, 0..=MAX_JITTER_MS)
                            .text("Down jitter (ms)"),
                    );
                    ui.end_row();
                    rate_slider(ui, &mut up.rate_kbit, "Up bandwidth");
                    rate_slider(ui, &mut down.rate_kbit, "Down bandwidth");
                    ui.end_row();
                    ui.add(
                        Slider::new(&mut up.loss_pct, 0.0..=MAX_LOSS_PCT)
                            .step_by(0.5)
                            .text("Up loss (%)"),
                    );
                    ui.add(
                        Slider::new(&mut down.loss_pct, 0.0..=MAX_LOSS_PCT)
                            .step_by(0.5)
                            .text("Down loss (%)"),
                    );
                    ui.end_row();
                });
            if !cfg.enabled {
                ui.add_space(4.0);
                ui.weak("These values take effect once impairment is on.");
            }
        },
    );
}

fn tunnels_section(ui: &mut Ui, tunnels: &[TunnelSnapshot]) {
    section(
        ui,
        "Proxy connections",
        "Every connection the browser opens goes through the local proxy. Bytes so far:",
        |ui| {
            if tunnels.is_empty() {
                ui.weak("None yet.");
                return;
            }
            egui::Grid::new("tunnels").striped(true).show(ui, |ui| {
                for t in tunnels {
                    ui.label(&t.target);
                    ui.label(format!("up {}", human_bytes(t.up_bytes)));
                    ui.label(format!("down {}", human_bytes(t.down_bytes)));
                    ui.end_row();
                }
            });
        },
    );
}

fn rate_slider(ui: &mut Ui, rate_kbit: &mut u64, label: &str) {
    let last = RATE_STEPS.len() - 1;
    let mut index = RATE_STEPS
        .iter()
        .position(|&r| r >= *rate_kbit)
        .unwrap_or(last);
    let slider = Slider::new(&mut index, 0..=last)
        .text(label)
        .custom_formatter(|v, _| rate_label(RATE_STEPS[(v as usize).min(last)]))
        .custom_parser(|text| {
            let kbit: f64 = text.trim().trim_end_matches("kbit/s").trim().parse().ok()?;
            RATE_STEPS
                .iter()
                .position(|&r| r as f64 >= kbit)
                .map(|i| i as f64)
        });
    if ui.add(slider).changed() {
        *rate_kbit = RATE_STEPS[index];
    }
}

fn rate_label(rate_kbit: u64) -> String {
    if rate_kbit == 0 {
        "unlimited".into()
    } else {
        format!("{rate_kbit} kbit/s")
    }
}

fn direction_label(dir: Option<Direction>) -> &'static str {
    match dir {
        None => "Both directions",
        Some(Direction::Up) => "Upload only",
        Some(Direction::Down) => "Download only",
    }
}

fn summary(p: &DirParams) -> String {
    let mut parts = Vec::new();
    if p.delay_ms > 0 {
        parts.push(format!("{} ms", p.delay_ms));
    }
    if p.jitter_ms > 0 {
        parts.push(format!("±{} ms", p.jitter_ms));
    }
    if p.rate_kbit > 0 {
        parts.push(format!("{} kbit/s", p.rate_kbit));
    }
    if p.loss_pct > 0.0 {
        parts.push(format!("{} % loss", p.loss_pct));
    }
    if parts.is_empty() {
        "-".into()
    } else {
        parts.join(", ")
    }
}

fn human_bytes(n: u64) -> String {
    match n {
        0..1_024 => format!("{n} B"),
        1_024..1_048_576 => format!("{:.1} KiB", n as f64 / 1024.0),
        _ => format!("{:.1} MiB", n as f64 / 1_048_576.0),
    }
}

struct Cells {
    direction: RichText,
    size: String,
    content: RichText,
}

fn one_line(text: &str, max_chars: usize) -> String {
    text.chars()
        .take(max_chars)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn entry_cells(e: &LogEntry) -> Cells {
    let direction = match e.dir() {
        Some(Direction::Up) => RichText::new("up").color(UP_COLOR),
        Some(Direction::Down) => RichText::new("down").color(DOWN_COLOR),
        None => RichText::new(""),
    };
    let (size, content) = match &e.kind {
        EntryKind::Frame {
            opcode,
            size,
            payload,
            ..
        } => {
            let text = match *opcode {
                OPCODE_TEXT => one_line(payload, 500),
                OPCODE_BINARY => format!("[binary] {}", hex_preview(payload, 32)),
                other => format!("[opcode {other}] {}", one_line(payload, 200)),
            };
            (size.to_string(), RichText::new(text).monospace())
        }
        EntryKind::Fault {
            rule,
            action,
            size,
            preview,
            ..
        } => (
            size.to_string(),
            RichText::new(format!(
                "{action} by rule #{rule}: {}",
                one_line(preview, 300)
            ))
            .color(FAULT_COLOR),
        ),
        EntryKind::Error { message } => (
            String::new(),
            RichText::new(one_line(message, 500)).color(ERROR_COLOR),
        ),
    };
    Cells {
        direction,
        size,
        content,
    }
}

fn hex_preview(base64: &str, max_bytes: usize) -> String {
    match BASE64.decode(base64) {
        Ok(bytes) => bytes
            .iter()
            .take(max_bytes)
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(" "),
        Err(_) => "(invalid base64)".into(),
    }
}

fn hex_dump(bytes: &[u8]) -> String {
    bytes
        .chunks(16)
        .enumerate()
        .map(|(row, chunk)| {
            let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
            let ascii: String = chunk
                .iter()
                .map(|&b| {
                    if b.is_ascii_graphic() || b == b' ' {
                        b as char
                    } else {
                        '.'
                    }
                })
                .collect();
            format!("{:06x}  {:<47}  {ascii}\n", row * 16, hex.join(" "))
        })
        .collect()
}

fn hex_detail(bytes: &[u8]) -> String {
    let mut text = hex_dump(&bytes[..bytes.len().min(DETAIL_HEX_LIMIT)]);
    if bytes.len() > DETAIL_HEX_LIMIT {
        text.push_str(&format!("… {} more bytes", bytes.len() - DETAIL_HEX_LIMIT));
    }
    text
}

/// Splits a text frame like `6.{"code":0}` into its numeric message id and JSON body.
fn split_message_id(text: &str) -> Option<(&str, &str)> {
    let (id, rest) = text.split_once('.')?;
    let is_json = matches!(rest.trim_start().as_bytes().first(), Some(b'{' | b'['));
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && is_json).then_some((id, rest))
}

fn pretty_json(text: &str) -> Option<String> {
    match serde_json::from_str(text) {
        Ok(value @ (Value::Object(_) | Value::Array(_))) => {
            serde_json::to_string_pretty(&value).ok()
        }
        _ => None,
    }
}

/// Returns the body to show, the message id split off the front of the frame, and whether
/// the body is formatted JSON.
fn detail_text(e: &LogEntry) -> (String, Option<String>, bool) {
    match &e.kind {
        EntryKind::Frame {
            opcode, payload, ..
        } if *opcode == OPCODE_BINARY => match BASE64.decode(payload) {
            Ok(bytes) => (hex_detail(&bytes), None, false),
            Err(e) => (format!("invalid base64: {e}"), None, false),
        },
        EntryKind::Fault {
            rule,
            action,
            preview,
            ..
        } => (
            format!("Rule #{rule} applied: {action}\n\n{preview}"),
            None,
            false,
        ),
        _ => {
            let text = e.text();
            if text.len() <= DETAIL_TEXT_LIMIT {
                if let Some(pretty) = pretty_json(text) {
                    return (pretty, None, true);
                }
                if let Some((id, rest)) = split_message_id(text)
                    && let Some(pretty) = pretty_json(rest)
                {
                    return (pretty, Some(id.to_string()), true);
                }
            }
            let mut shown: String = text.chars().take(DETAIL_TEXT_LIMIT).collect();
            if shown.len() < text.len() {
                shown.push_str("\n… truncated");
            }
            (shown, None, false)
        }
    }
}

fn parse_hosts(text: &str) -> Vec<String> {
    text.split([',', ' '])
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .map(String::from)
        .collect()
}
