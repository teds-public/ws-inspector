use std::fs::File;
use std::io::BufWriter;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ratatui::crossterm::event::{
    Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
};
use tokio::sync::mpsc;
use wsi_browser::{Browser, LaunchOptions};
use wsi_core::{Action, Direction, EntryKind, Event, Pattern, Rule, Store, now_ms};
use wsi_netsim::{DirParams, NetControl, PRESETS};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Traffic,
    Network,
    Rules,
}

impl Tab {
    pub const ALL: [Tab; 3] = [Tab::Traffic, Tab::Network, Tab::Rules];

    pub fn index(self) -> usize {
        Tab::ALL.iter().position(|&t| t == self).unwrap_or(0)
    }
}

pub enum BrowserState {
    Stopped,
    Launching,
    Running(Box<Browser>),
    Failed(String),
}

/// Receivers the main loop polls and feeds back with `App::on_event` and `App::on_launched`.
pub struct Channels {
    pub events: mpsc::UnboundedReceiver<Event>,
    pub launched: mpsc::Receiver<anyhow::Result<Browser>>,
}

#[derive(Default)]
pub struct TrafficView {
    /// 0 is "all connections"; n is connection n - 1.
    pub conn: usize,
    pub selected: usize,
    pub offset: usize,
    pub follow: bool,
    pub dir: Option<Direction>,
    pub filter: String,
    pub editing_filter: bool,
}

pub const NET_FIELDS: [&str; 11] = [
    "Impairment",
    "↑ delay",
    "↑ jitter",
    "↑ bandwidth",
    "↑ loss",
    "↓ delay",
    "↓ jitter",
    "↓ bandwidth",
    "↓ loss",
    "Hosts",
    "Stall length",
];
pub const HOSTS_FIELD: usize = 9;
pub const STALL_FIELD: usize = 10;
pub const MAX_DELAY_MS: u64 = 5_000;
pub const MAX_JITTER_MS: u64 = 2_000;
pub const MAX_LOSS_PCT: f64 = 50.0;
/// kbit/s; 0 is unlimited.
pub const RATE_STEPS: [u64; 14] = [
    0, 64, 128, 256, 512, 750, 1_000, 1_600, 3_000, 5_000, 9_000, 20_000, 50_000, 100_000,
];

pub struct NetworkView {
    pub field: usize,
    pub stall_secs: u64,
    pub next_preset: usize,
    pub hosts_edit: Option<String>,
}

#[derive(Default)]
pub struct RulesView {
    pub selected: usize,
    pub form: Option<RuleForm>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchKind {
    Any,
    Substring,
    Regex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    Drop,
    Delay,
    Duplicate,
    Replace,
}

pub const FORM_FIELDS: [&str; 9] = [
    "URL contains",
    "Direction",
    "Match",
    "Pattern",
    "Probability",
    "Action",
    "Delay (ms)",
    "Replace with",
    "Enabled",
];
const FORM_URL: usize = 0;
const FORM_PATTERN: usize = 3;
const FORM_REPLACE: usize = 7;

pub struct RuleForm {
    pub id: Option<u64>,
    pub field: usize,
    pub editing: bool,
    pub url_contains: String,
    pub direction: Option<Direction>,
    pub match_kind: MatchKind,
    pub pattern: String,
    pub probability: f64,
    pub action: ActionKind,
    pub delay_ms: u64,
    pub replace_with: String,
    pub enabled: bool,
}

impl RuleForm {
    fn from_rule(rule: &Rule, id: Option<u64>) -> Self {
        let (match_kind, pattern) = match &rule.pattern {
            None => (MatchKind::Any, String::new()),
            Some(Pattern::Substring(s)) => (MatchKind::Substring, s.clone()),
            Some(Pattern::Regex(s)) => (MatchKind::Regex, s.clone()),
        };
        let (action, delay_ms, replace_with) = match &rule.action {
            Action::Drop => (ActionKind::Drop, 500, String::new()),
            Action::Delay { ms } => (ActionKind::Delay, *ms, String::new()),
            Action::Duplicate => (ActionKind::Duplicate, 500, String::new()),
            Action::Replace { with } => (ActionKind::Replace, 500, with.clone()),
        };
        RuleForm {
            id,
            field: 0,
            editing: false,
            url_contains: rule.url_contains.clone(),
            direction: rule.direction,
            match_kind,
            pattern,
            probability: rule.probability,
            action,
            delay_ms,
            replace_with,
            enabled: rule.enabled,
        }
    }

    fn to_rule(&self, id: u64) -> Rule {
        let pattern = match self.match_kind {
            _ if self.pattern.is_empty() => None,
            MatchKind::Any => None,
            MatchKind::Substring => Some(Pattern::Substring(self.pattern.clone())),
            MatchKind::Regex => Some(Pattern::Regex(self.pattern.clone())),
        };
        let action = match self.action {
            ActionKind::Drop => Action::Drop,
            ActionKind::Delay => Action::Delay { ms: self.delay_ms },
            ActionKind::Duplicate => Action::Duplicate,
            ActionKind::Replace => Action::Replace {
                with: self.replace_with.clone(),
            },
        };
        Rule {
            id,
            enabled: self.enabled,
            url_contains: self.url_contains.trim().to_string(),
            direction: self.direction,
            pattern,
            probability: self.probability.clamp(0.0, 1.0),
            action,
        }
    }

    fn text_field(&mut self) -> Option<&mut String> {
        match self.field {
            FORM_URL => Some(&mut self.url_contains),
            FORM_PATTERN => Some(&mut self.pattern),
            FORM_REPLACE => Some(&mut self.replace_with),
            _ => None,
        }
    }

    fn adjust(&mut self, steps: i64) {
        match self.field {
            1 => {
                self.direction = cycle(
                    &[None, Some(Direction::Up), Some(Direction::Down)],
                    self.direction,
                    steps,
                )
            }
            2 => {
                self.match_kind = cycle(
                    &[MatchKind::Any, MatchKind::Substring, MatchKind::Regex],
                    self.match_kind,
                    steps,
                )
            }
            4 => {
                self.probability = ((self.probability * 100.0).round() + steps as f64 * 5.0)
                    .clamp(0.0, 100.0)
                    / 100.0
            }
            5 => {
                self.action = cycle(
                    &[
                        ActionKind::Drop,
                        ActionKind::Delay,
                        ActionKind::Duplicate,
                        ActionKind::Replace,
                    ],
                    self.action,
                    steps,
                )
            }
            6 => step_u64(&mut self.delay_ms, steps * 50, 60_000),
            8 => self.enabled = !self.enabled,
            _ => {}
        }
    }
}

fn cycle<T: Copy + PartialEq>(options: &[T], current: T, steps: i64) -> T {
    let len = options.len() as i64;
    let index = options.iter().position(|&o| o == current).unwrap_or(0) as i64;
    options[(index + steps).rem_euclid(len) as usize]
}

fn step_u64(value: &mut u64, delta: i64, max: u64) {
    *value = (*value as i64 + delta).clamp(0, max as i64) as u64;
}

fn step_rate(value: &mut u64, steps: i64) {
    let last = RATE_STEPS.len() - 1;
    let index = RATE_STEPS.iter().position(|&r| r >= *value).unwrap_or(last) as i64;
    *value = RATE_STEPS[(index + steps).clamp(0, last as i64) as usize];
}

enum TextKey {
    Editing,
    Done,
    Cancel,
}

fn edit_text(text: &mut String, key: KeyEvent) -> TextKey {
    match key.code {
        KeyCode::Enter => TextKey::Done,
        KeyCode::Esc => TextKey::Cancel,
        KeyCode::Backspace => {
            text.pop();
            TextKey::Editing
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
            text.push(c);
            TextKey::Editing
        }
        _ => TextKey::Editing,
    }
}

pub struct App {
    pub tab: Tab,
    pub store: Store,
    pub net: Arc<NetControl>,
    pub proxy_addr: SocketAddr,
    pub browser: BrowserState,
    pub rules: Vec<Rule>,
    pub traffic: TrafficView,
    pub network: NetworkView,
    pub rules_view: RulesView,
    pub status: String,
    pub quit: bool,
    pub export_dir: PathBuf,
    pub started_ms: f64,
    next_rule_id: u64,
    launch_opts: LaunchOptions,
    events_tx: mpsc::UnboundedSender<Event>,
    launch_tx: mpsc::Sender<anyhow::Result<Browser>>,
}

impl App {
    pub fn new(
        net: Arc<NetControl>,
        proxy_addr: SocketAddr,
        launch_opts: LaunchOptions,
        export_dir: PathBuf,
    ) -> (App, Channels) {
        let (events_tx, events) = mpsc::unbounded_channel();
        let (launch_tx, launched) = mpsc::channel(1);
        let app = App {
            tab: Tab::Traffic,
            store: Store::default(),
            net,
            proxy_addr,
            browser: BrowserState::Stopped,
            rules: Vec::new(),
            traffic: TrafficView {
                follow: true,
                ..Default::default()
            },
            network: NetworkView {
                field: 0,
                stall_secs: 5,
                next_preset: 0,
                hosts_edit: None,
            },
            rules_view: RulesView::default(),
            status: "Press o to open the browser.".into(),
            quit: false,
            export_dir,
            started_ms: now_ms(),
            next_rule_id: 1,
            launch_opts,
            events_tx,
            launch_tx,
        };
        (app, Channels { events, launched })
    }

    pub fn on_event(&mut self, event: Event) {
        self.store.apply(event);
    }

    pub fn on_launched(&mut self, result: anyhow::Result<Browser>) {
        match result {
            Ok(browser) => {
                // Rules may have changed while the browser was starting.
                browser.set_rules(self.rules.clone());
                self.status = format!("Browser started (pid {}).", browser.pid());
                self.browser = BrowserState::Running(Box::new(browser));
            }
            Err(e) => {
                self.status = format!("Browser failed to start: {e:#}");
                self.browser = BrowserState::Failed(format!("{e:#}"));
            }
        }
    }

    pub fn on_tick(&mut self) {
        if let BrowserState::Running(browser) = &mut self.browser
            && browser.has_exited()
        {
            self.browser = BrowserState::Stopped;
            self.status = "The browser was closed. Press o to open it again.".into();
        }
    }

    pub async fn shutdown(&mut self) {
        if let BrowserState::Running(browser) =
            std::mem::replace(&mut self.browser, BrowserState::Stopped)
        {
            browser.shutdown().await;
        }
    }

    pub fn on_terminal_event(&mut self, event: TermEvent) {
        if let TermEvent::Key(key) = event
            && key.kind != KeyEventKind::Release
        {
            self.on_key(key);
        }
    }

    pub fn is_editing_text(&self) -> bool {
        self.traffic.editing_filter
            || self.network.hosts_edit.is_some()
            || self.rules_view.form.as_ref().is_some_and(|f| f.editing)
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if self.traffic.editing_filter {
            if let TextKey::Cancel = edit_text(&mut self.traffic.filter, key) {
                self.traffic.filter.clear();
            }
            if !matches!(key.code, KeyCode::Char(_) | KeyCode::Backspace) {
                self.traffic.editing_filter = false;
            }
            return;
        }
        if let Some(hosts) = &mut self.network.hosts_edit {
            match edit_text(hosts, key) {
                TextKey::Editing => {}
                TextKey::Cancel => self.network.hosts_edit = None,
                TextKey::Done => {
                    let hosts = self.network.hosts_edit.take().unwrap_or_default();
                    let mut cfg = self.net.config();
                    cfg.hosts = hosts
                        .split([',', ' '])
                        .map(str::trim)
                        .filter(|h| !h.is_empty())
                        .map(String::from)
                        .collect();
                    self.net.set_config(cfg);
                }
            }
            return;
        }
        if self.rules_view.form.is_some() {
            self.form_key(key);
            return;
        }

        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('1') => self.tab = Tab::Traffic,
            KeyCode::Char('2') => self.tab = Tab::Network,
            KeyCode::Char('3') => self.tab = Tab::Rules,
            KeyCode::Tab => self.tab = Tab::ALL[(self.tab.index() + 1) % Tab::ALL.len()],
            KeyCode::BackTab => {
                self.tab = Tab::ALL[(self.tab.index() + Tab::ALL.len() - 1) % Tab::ALL.len()]
            }
            KeyCode::Char('o') => self.launch(),
            KeyCode::Char('E') => self.export(),
            KeyCode::Char('C') => {
                self.store.clear();
                self.traffic.conn = 0;
                self.traffic.selected = 0;
                self.traffic.follow = true;
                self.status = "Log cleared.".into();
            }
            _ => match self.tab {
                Tab::Traffic => self.traffic_key(key),
                Tab::Network => self.network_key(key),
                Tab::Rules => self.rules_key(key),
            },
        }
    }

    fn launch(&mut self) {
        if matches!(
            self.browser,
            BrowserState::Launching | BrowserState::Running(_)
        ) {
            self.status = "The browser is already open.".into();
            return;
        }
        self.browser = BrowserState::Launching;
        self.status = "Starting the browser…".into();
        let opts = self.launch_opts.clone();
        let events = self.events_tx.clone();
        let rules = self.rules.clone();
        let done = self.launch_tx.clone();
        tokio::spawn(async move {
            let result = Browser::launch(&opts, events, rules).await;
            // If the app is gone, dropping the Browser here kills the process.
            done.send(result).await.ok();
        });
    }

    fn export(&mut self) {
        let path = self
            .export_dir
            .join(format!("ws-inspector-{}.json", now_ms() as u64));
        let written = File::create(&path)
            .map_err(anyhow::Error::from)
            .and_then(|f| {
                serde_json::to_writer_pretty(BufWriter::new(f), &self.store.export())
                    .map_err(anyhow::Error::from)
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

    /// Indices into `store.entries()` that pass the connection, direction and text filters.
    pub fn visible_entries(&self) -> Vec<usize> {
        let conns = self.store.connections();
        let conn = self.traffic.conn.checked_sub(1);
        let filter = self.traffic.filter.as_str();
        self.store
            .entries()
            .iter()
            .enumerate()
            .filter(|(_, e)| conn.is_none_or(|c| e.conn == Some(c)))
            .filter(|(_, e)| self.traffic.dir.is_none_or(|d| e.dir() == Some(d)))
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

    fn traffic_key(&mut self, key: KeyEvent) {
        let t = &mut self.traffic;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                t.follow = false;
                t.selected = t.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') => t.selected += 1,
            KeyCode::PageUp => {
                t.follow = false;
                t.selected = t.selected.saturating_sub(20);
            }
            KeyCode::PageDown => t.selected += 20,
            KeyCode::Home => {
                t.follow = false;
                t.selected = 0;
            }
            KeyCode::End => t.follow = true,
            KeyCode::Left | KeyCode::Char('[') => {
                t.conn = t.conn.saturating_sub(1);
                t.follow = true;
            }
            KeyCode::Right | KeyCode::Char(']') => {
                t.conn = (t.conn + 1).min(self.store.connections().len());
                t.follow = true;
            }
            KeyCode::Char('/') => t.editing_filter = true,
            KeyCode::Char('d') => {
                t.dir = cycle(
                    &[None, Some(Direction::Up), Some(Direction::Down)],
                    t.dir,
                    1,
                )
            }
            KeyCode::Char('f') => t.follow = !t.follow,
            _ => {}
        }
    }

    fn network_key(&mut self, key: KeyEvent) {
        let steps = if key.modifiers.contains(KeyModifiers::SHIFT) {
            10
        } else {
            1
        };
        match key.code {
            KeyCode::Up => self.network.field = self.network.field.saturating_sub(1),
            KeyCode::Down => {
                self.network.field = (self.network.field + 1).min(NET_FIELDS.len() - 1)
            }
            KeyCode::Left => self.adjust_net(-steps),
            KeyCode::Right => self.adjust_net(steps),
            KeyCode::Char(' ') => {
                let mut cfg = self.net.config();
                cfg.enabled = !cfg.enabled;
                self.net.set_config(cfg);
            }
            KeyCode::Enter if self.network.field == HOSTS_FIELD => {
                self.network.hosts_edit = Some(self.net.config().hosts.join(", "));
            }
            KeyCode::Char('p') => {
                let preset = &PRESETS[self.network.next_preset % PRESETS.len()];
                self.network.next_preset = (self.network.next_preset + 1) % PRESETS.len();
                let mut cfg = self.net.config();
                cfg.enabled = true;
                cfg.up = preset.up;
                cfg.down = preset.down;
                self.net.set_config(cfg);
                self.status = format!("Preset applied: {}", preset.name);
            }
            KeyCode::Char('r') => {
                let mut cfg = self.net.config();
                cfg.up = DirParams::default();
                cfg.down = DirParams::default();
                self.net.set_config(cfg);
                self.status = "Network parameters reset.".into();
            }
            KeyCode::Char('s') => {
                self.net
                    .stall_for(Duration::from_secs(self.network.stall_secs));
                self.status = format!(
                    "Stalling targeted connections for {} s.",
                    self.network.stall_secs
                );
            }
            KeyCode::Char('x') => {
                self.net.cut();
                self.status = "Cut targeted connections.".into();
            }
            _ => {}
        }
    }

    fn adjust_net(&mut self, steps: i64) {
        let field = self.network.field;
        if field == STALL_FIELD {
            step_u64(&mut self.network.stall_secs, steps, 120);
            self.network.stall_secs = self.network.stall_secs.max(1);
            return;
        }
        let mut cfg = self.net.config();
        let params = if (1..=4).contains(&field) {
            &mut cfg.up
        } else {
            &mut cfg.down
        };
        match field {
            0 => cfg.enabled = !cfg.enabled,
            1 | 5 => step_u64(&mut params.delay_ms, steps * 10, MAX_DELAY_MS),
            2 | 6 => step_u64(&mut params.jitter_ms, steps * 10, MAX_JITTER_MS),
            3 | 7 => step_rate(&mut params.rate_kbit, steps.signum() * steps.abs().min(3)),
            4 | 8 => {
                params.loss_pct = (params.loss_pct + steps as f64 * 0.5).clamp(0.0, MAX_LOSS_PCT)
            }
            _ => return,
        }
        self.net.set_config(cfg);
    }

    fn rules_key(&mut self, key: KeyEvent) {
        let count = self.rules.len();
        let view = &mut self.rules_view;
        match key.code {
            KeyCode::Up => view.selected = view.selected.saturating_sub(1),
            KeyCode::Down => view.selected = (view.selected + 1).min(count.saturating_sub(1)),
            KeyCode::Char('a') => view.form = Some(RuleForm::from_rule(&Rule::new(0), None)),
            KeyCode::Enter | KeyCode::Char('e') => {
                if let Some(rule) = self.rules.get(view.selected) {
                    view.form = Some(RuleForm::from_rule(rule, Some(rule.id)));
                }
            }
            KeyCode::Char(' ') => {
                if let Some(rule) = self.rules.get_mut(view.selected) {
                    rule.enabled = !rule.enabled;
                    self.push_rules();
                }
            }
            KeyCode::Char('x') | KeyCode::Delete if view.selected < count => {
                self.rules.remove(view.selected);
                self.rules_view.selected = self
                    .rules_view
                    .selected
                    .min(self.rules.len().saturating_sub(1));
                self.push_rules();
            }
            _ => {}
        }
    }

    fn form_key(&mut self, key: KeyEvent) {
        let Some(form) = &mut self.rules_view.form else {
            return;
        };
        if form.editing {
            if let Some(text) = form.text_field()
                && !matches!(edit_text(text, key), TextKey::Editing)
            {
                form.editing = false;
            }
            return;
        }
        let steps = if key.modifiers.contains(KeyModifiers::SHIFT) {
            10
        } else {
            1
        };
        match key.code {
            KeyCode::Esc => self.rules_view.form = None,
            KeyCode::Up => form.field = form.field.saturating_sub(1),
            KeyCode::Down => form.field = (form.field + 1).min(FORM_FIELDS.len() - 1),
            KeyCode::Left => form.adjust(-steps),
            KeyCode::Right => form.adjust(steps),
            KeyCode::Enter => {
                if form.text_field().is_some() {
                    form.editing = true;
                } else {
                    form.adjust(1);
                }
            }
            KeyCode::Char('s') => self.save_form(),
            _ => {}
        }
    }

    fn save_form(&mut self) {
        let Some(form) = self.rules_view.form.take() else {
            return;
        };
        match form
            .id
            .and_then(|id| self.rules.iter().position(|r| r.id == id))
        {
            Some(index) => self.rules[index] = form.to_rule(self.rules[index].id),
            None => {
                let id = self.next_rule_id;
                self.next_rule_id += 1;
                self.rules.push(form.to_rule(id));
                self.rules_view.selected = self.rules.len() - 1;
            }
        }
        self.push_rules();
        self.status = "Rule saved.".into();
    }

    fn push_rules(&self) {
        if let BrowserState::Running(browser) = &self.browser {
            browser.set_rules(self.rules.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::crossterm::event::KeyEvent;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    async fn app() -> App {
        let net = NetControl::new();
        let opts = LaunchOptions::new(std::env::temp_dir());
        App::new(
            net,
            "127.0.0.1:1".parse().unwrap(),
            opts,
            std::env::temp_dir(),
        )
        .0
    }

    #[tokio::test]
    async fn network_keys_change_live_config() {
        let mut a = app().await;
        a.on_key(key(KeyCode::Char('2')));
        a.on_key(key(KeyCode::Down));
        for _ in 0..10 {
            a.on_key(key(KeyCode::Right));
        }
        a.on_key(key(KeyCode::Char(' ')));
        let cfg = a.net.config();
        assert!(cfg.enabled);
        assert_eq!(cfg.up.delay_ms, 100);

        a.network.field = 3;
        a.on_key(key(KeyCode::Right));
        assert_eq!(a.net.config().up.rate_kbit, 64);

        a.network.field = HOSTS_FIELD;
        a.on_key(key(KeyCode::Enter));
        for c in "a.com, b.com:8443".chars() {
            a.on_key(key(KeyCode::Char(c)));
        }
        a.on_key(key(KeyCode::Enter));
        assert_eq!(a.net.config().hosts, ["a.com", "b.com:8443"]);
    }

    #[tokio::test]
    async fn rule_form_builds_rule() {
        let mut a = app().await;
        a.on_key(key(KeyCode::Char('3')));
        a.on_key(key(KeyCode::Char('a')));
        a.on_key(key(KeyCode::Down)); // Direction
        a.on_key(key(KeyCode::Right)); // up
        a.on_key(key(KeyCode::Down)); // Match
        a.on_key(key(KeyCode::Right)); // substring
        a.on_key(key(KeyCode::Down)); // Pattern
        a.on_key(key(KeyCode::Enter));
        for c in "ping".chars() {
            a.on_key(key(KeyCode::Char(c)));
        }
        a.on_key(key(KeyCode::Enter));
        a.on_key(key(KeyCode::Down)); // Probability
        a.on_key(key(KeyCode::Left)); // 95%
        a.on_key(key(KeyCode::Down)); // Action
        a.on_key(key(KeyCode::Right)); // delay
        a.on_key(key(KeyCode::Char('s')));

        assert_eq!(a.rules.len(), 1);
        let r = &a.rules[0];
        assert_eq!(r.direction, Some(Direction::Up));
        assert_eq!(r.pattern, Some(Pattern::Substring("ping".into())));
        assert!((r.probability - 0.95).abs() < 1e-9);
        assert_eq!(r.action, Action::Delay { ms: 500 });

        a.on_key(key(KeyCode::Char(' ')));
        assert!(!a.rules[0].enabled);
        a.on_key(key(KeyCode::Char('x')));
        assert!(a.rules.is_empty());
    }

    #[tokio::test]
    async fn filters_select_entries() {
        let mut a = app().await;
        for (id, dir, text) in [
            ("1", Direction::Up, "hello"),
            ("2", Direction::Down, "world"),
        ] {
            a.on_event(Event::Created {
                request_id: id.into(),
                url: format!("ws://h/{id}"),
            });
            a.on_event(Event::Frame {
                request_id: id.into(),
                dir,
                opcode: 1,
                payload: text.into(),
            });
        }
        assert_eq!(a.visible_entries().len(), 2);
        a.on_key(key(KeyCode::Char('d')));
        assert_eq!(a.visible_entries(), [0]);
        a.on_key(key(KeyCode::Char('d')));
        a.on_key(key(KeyCode::Right));
        a.on_key(key(KeyCode::Right));
        assert_eq!(a.visible_entries(), [1]);
        a.on_key(key(KeyCode::Left));
        a.on_key(key(KeyCode::Left));
        a.on_key(key(KeyCode::Char('d')));
        a.on_key(key(KeyCode::Char('/')));
        for c in "h/2".chars() {
            a.on_key(key(KeyCode::Char(c)));
        }
        a.on_key(key(KeyCode::Enter));
        assert_eq!(a.visible_entries(), [1]);
    }
}
