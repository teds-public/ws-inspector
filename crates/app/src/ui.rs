use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{
    Block, Cell, Clear, List, ListItem, ListState, Paragraph, Row, Table, Tabs, Wrap,
};
use wsi_core::{ConnState, EntryKind, LogEntry, OPCODE_BINARY, OPCODE_TEXT};
use wsi_netsim::{DirParams, PRESETS};

use crate::app::{
    ActionKind, App, BrowserState, FORM_FIELDS, HOSTS_FIELD, MAX_DELAY_MS, MAX_JITTER_MS,
    MAX_LOSS_PCT, MatchKind, NET_FIELDS, RATE_STEPS, RuleForm, STALL_FIELD, Tab,
};

const DETAIL_TEXT_LIMIT: usize = 16 * 1024;
const DETAIL_HEX_LIMIT: usize = 2 * 1024;
const SLIDER_WIDTH: usize = 24;

pub fn draw(f: &mut Frame, app: &mut App) {
    let [header, tabs, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(2),
    ])
    .areas(f.area());

    f.render_widget(Paragraph::new(header_line(app)), header);
    f.render_widget(
        Tabs::new(["1 Traffic", "2 Network", "3 Rules"])
            .select(app.tab.index())
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
        tabs,
    );
    match app.tab {
        Tab::Traffic => draw_traffic(f, body, app),
        Tab::Network => draw_network(f, body, app),
        Tab::Rules => draw_rules(f, body, app),
    }
    f.render_widget(
        Paragraph::new(vec![
            Line::from(hints(app)).dark_gray(),
            Line::from(app.status.clone()),
        ]),
        footer,
    );
}

fn header_line(app: &App) -> Line<'static> {
    let browser = match &app.browser {
        BrowserState::Stopped => "closed (o opens)".to_string(),
        BrowserState::Launching => "starting…".to_string(),
        BrowserState::Running(b) => format!("pid {}", b.pid()),
        BrowserState::Failed(_) => "failed".to_string(),
    };
    let cfg = app.net.config();
    let net = if cfg.enabled {
        Span::styled(
            format!("ON ↑{} ↓{}", summary(&cfg.up), summary(&cfg.down)),
            Style::new().fg(Color::Yellow),
        )
    } else {
        Span::raw("off")
    };
    let stall = app
        .net
        .stall_remaining()
        .map(|d| format!(" STALL {:.1}s", d.as_secs_f64()))
        .unwrap_or_default();
    let active_rules = app.rules.iter().filter(|r| r.enabled).count();
    Line::from(vec![
        Span::styled("WS Inspector", Style::new().add_modifier(Modifier::BOLD)),
        Span::raw(format!(
            " │ Browser {browser} │ Proxy {} ({} conns) │ Net ",
            app.proxy_addr,
            app.net.tunnels().len()
        )),
        net,
        Span::styled(stall, Style::new().fg(Color::Red)),
        Span::raw(format!(
            " │ Rules {active_rules}/{} │ {} entries",
            app.rules.len(),
            app.store.entries().len()
        )),
    ])
}

fn summary(p: &DirParams) -> String {
    let mut parts = Vec::new();
    if p.delay_ms > 0 {
        parts.push(format!("{}ms", p.delay_ms));
    }
    if p.jitter_ms > 0 {
        parts.push(format!("±{}", p.jitter_ms));
    }
    if p.rate_kbit > 0 {
        parts.push(format!("{}kbit", p.rate_kbit));
    }
    if p.loss_pct > 0.0 {
        parts.push(format!("{}%", p.loss_pct));
    }
    if parts.is_empty() {
        "-".into()
    } else {
        parts.join(" ")
    }
}

fn hints(app: &App) -> &'static str {
    if app.is_editing_text() {
        return "Type text · Enter done · Esc cancel";
    }
    if app.rules_view.form.is_some() {
        return "↑/↓ field · ←/→ change (Shift ×10) · Enter edit text · s save · Esc cancel";
    }
    match app.tab {
        Tab::Traffic => {
            "←/→ connection · ↑/↓ PgUp/PgDn message · End follow · / filter · d direction · C clear · E export · o browser · q quit"
        }
        Tab::Network => {
            "↑/↓ field · ←/→ adjust (Shift ×10) · Space on/off · Enter hosts · p preset · r reset · s stall · x cut · q quit"
        }
        Tab::Rules => "a add · Enter edit · Space on/off · x delete · ↑/↓ select · q quit",
    }
}

fn seconds(app: &App, at: Option<f64>) -> String {
    at.map_or_else(
        || "-".into(),
        |t| format!("{:.3}", (t - app.started_ms) / 1000.0),
    )
}

fn draw_traffic(f: &mut Frame, area: Rect, app: &mut App) {
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(32), Constraint::Min(30)]).areas(area);

    let mut items = vec![ListItem::new(format!(
        "All connections ({} entries)",
        app.store.entries().len()
    ))];
    for c in app.store.connections() {
        let (label, color) = match c.state {
            ConnState::Connecting => ("connecting", Color::Yellow),
            ConnState::Open => ("open", Color::Green),
            ConnState::Closed => ("closed", Color::DarkGray),
            ConnState::Error => ("error", Color::Red),
        };
        items.push(ListItem::new(vec![
            Line::from(vec![
                Span::styled(format!("{label:<11}"), Style::new().fg(color)),
                Span::raw(c.url.clone()),
            ]),
            Line::from(format!(
                "  {} msgs · opened {} · closed {}",
                c.messages,
                seconds(app, c.opened_at),
                seconds(app, c.closed_at)
            ))
            .dark_gray(),
        ]));
    }
    app.traffic.conn = app.traffic.conn.min(app.store.connections().len());
    let mut state = ListState::default().with_selected(Some(app.traffic.conn));
    f.render_stateful_widget(
        List::new(items)
            .block(Block::bordered().title(" Connections "))
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
        left,
        &mut state,
    );

    let [bar, table_area, detail_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(10),
    ])
    .areas(right);

    let t = &app.traffic;
    let cursor = if t.editing_filter { "█" } else { "" };
    let dir = t.dir.map_or("both", |d| d.label());
    f.render_widget(
        Paragraph::new(format!(
            " Filter: {}{cursor}   Direction: {dir}   Follow: {}",
            t.filter,
            if t.follow { "on" } else { "off" }
        )),
        bar,
    );

    let visible = app.visible_entries();
    let rows_shown = table_area.height.saturating_sub(3).max(1) as usize;
    let t = &mut app.traffic;
    if visible.is_empty() {
        t.selected = 0;
        t.offset = 0;
    } else {
        if t.follow {
            t.selected = visible.len() - 1;
        }
        t.selected = t.selected.min(visible.len() - 1);
        if t.selected < t.offset {
            t.offset = t.selected;
        } else if t.selected >= t.offset + rows_shown {
            t.offset = t.selected + 1 - rows_shown;
        }
    }
    let (selected, offset) = (t.selected, t.offset);
    let end = (offset + rows_shown).min(visible.len());
    let rows: Vec<Row> = visible[offset.min(end)..end]
        .iter()
        .enumerate()
        .map(|(n, &i)| entry_row(app, &app.store.entries()[i], offset + n == selected))
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(10),
            Constraint::Length(2),
            Constraint::Length(8),
            Constraint::Min(10),
        ],
    )
    .header(Row::new(["Time (s)", "", "Bytes", "Content"]).add_modifier(Modifier::BOLD))
    .block(Block::bordered().title(format!(
        " Messages {}/{} ",
        visible.len(),
        app.store.entries().len()
    )));
    f.render_widget(table, table_area);

    let detail_text = visible
        .get(selected)
        .map(|&i| detail(app, &app.store.entries()[i]))
        .unwrap_or_default();
    f.render_widget(
        Paragraph::new(detail_text)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(" Selected message ")),
        detail_area,
    );
}

fn one_line(text: &str, max_chars: usize) -> String {
    text.chars()
        .take(max_chars)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn entry_row<'a>(app: &App, e: &LogEntry, selected: bool) -> Row<'a> {
    let time = seconds(app, Some(e.at));
    let arrow = e.dir().map_or("", |d| d.arrow());
    let (size, content, style) = match &e.kind {
        EntryKind::Frame {
            opcode,
            size,
            payload,
            ..
        } => {
            let content = match *opcode {
                OPCODE_TEXT => one_line(payload, 400),
                OPCODE_BINARY => format!("[binary] {}", hex_preview(payload, 32)),
                other => format!("[opcode {other}] {}", one_line(payload, 200)),
            };
            (size.to_string(), content, Style::new())
        }
        EntryKind::Fault {
            rule,
            action,
            size,
            preview,
            ..
        } => (
            size.to_string(),
            format!("⚠ {action} (rule #{rule}): {}", one_line(preview, 300)),
            Style::new().fg(Color::Yellow),
        ),
        EntryKind::Error { message } => (
            String::new(),
            one_line(message, 400),
            Style::new().fg(Color::Red),
        ),
    };
    let style = if selected {
        style.add_modifier(Modifier::REVERSED)
    } else {
        style
    };
    Row::new(vec![
        Cell::from(time),
        Cell::from(arrow),
        Cell::from(size),
        Cell::from(content),
    ])
    .style(style)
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

fn hex_dump(bytes: &[u8]) -> Vec<Line<'static>> {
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
            Line::from(format!("{:06x}  {:<47}  {ascii}", row * 16, hex.join(" ")))
        })
        .collect()
}

fn detail(app: &App, e: &LogEntry) -> Text<'static> {
    let url = e
        .conn
        .and_then(|c| app.store.connections().get(c))
        .map_or("(no connection)", |c| c.url.as_str());
    let dir = e.dir().map_or("", |d| d.label());
    let mut lines = vec![
        Line::from(format!(
            "{url}  ·  t={}s  ·  {dir}",
            seconds(app, Some(e.at))
        ))
        .dark_gray(),
    ];
    match &e.kind {
        EntryKind::Frame {
            opcode, payload, ..
        } if *opcode == OPCODE_BINARY => match BASE64.decode(payload) {
            Ok(bytes) => {
                lines.extend(hex_dump(&bytes[..bytes.len().min(DETAIL_HEX_LIMIT)]));
                if bytes.len() > DETAIL_HEX_LIMIT {
                    lines.push(Line::from(format!(
                        "… {} more bytes",
                        bytes.len() - DETAIL_HEX_LIMIT
                    )));
                }
            }
            Err(e) => lines.push(Line::from(format!("invalid base64: {e}"))),
        },
        EntryKind::Fault {
            rule,
            action,
            preview,
            ..
        } => {
            lines.push(Line::from(format!("Rule #{rule} applied: {action}")).yellow());
            lines.extend(preview.lines().map(|l| Line::from(l.to_string())));
        }
        _ => {
            let text = e.text();
            let shown: String = text.chars().take(DETAIL_TEXT_LIMIT).collect();
            lines.extend(shown.lines().map(|l| Line::from(l.to_string())));
            if shown.len() < text.len() {
                lines.push(Line::from("… truncated").dark_gray());
            }
        }
    }
    Text::from(lines)
}

fn slider(ratio: f64) -> String {
    let filled = (ratio.clamp(0.0, 1.0) * SLIDER_WIDTH as f64).round() as usize;
    format!(
        "{}{}",
        "█".repeat(filled),
        "░".repeat(SLIDER_WIDTH - filled)
    )
}

fn rate_ratio(rate: u64) -> f64 {
    let index = RATE_STEPS
        .iter()
        .position(|&r| r >= rate)
        .unwrap_or(RATE_STEPS.len() - 1);
    index as f64 / (RATE_STEPS.len() - 1) as f64
}

fn draw_network(f: &mut Frame, area: Rect, app: &App) {
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(62), Constraint::Min(24)]).areas(area);
    let cfg = app.net.config();

    let items: Vec<ListItem> = NET_FIELDS
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let p = if (1..=4).contains(&i) {
                &cfg.up
            } else {
                &cfg.down
            };
            let (value, ratio) = match i {
                0 => ((if cfg.enabled { "ON" } else { "off" }).to_string(), None),
                1 | 5 => (
                    format!("{} ms", p.delay_ms),
                    Some(p.delay_ms as f64 / MAX_DELAY_MS as f64),
                ),
                2 | 6 => (
                    format!("{} ms", p.jitter_ms),
                    Some(p.jitter_ms as f64 / MAX_JITTER_MS as f64),
                ),
                3 | 7 => (
                    if p.rate_kbit == 0 {
                        "unlimited".into()
                    } else {
                        format!("{} kbit/s", p.rate_kbit)
                    },
                    Some(rate_ratio(p.rate_kbit)),
                ),
                4 | 8 => (
                    format!("{:.1} %", p.loss_pct),
                    Some(p.loss_pct / MAX_LOSS_PCT),
                ),
                HOSTS_FIELD => (
                    match &app.network.hosts_edit {
                        Some(text) => format!("{text}█"),
                        None if cfg.hosts.is_empty() => "(all hosts)".into(),
                        None => cfg.hosts.join(", "),
                    },
                    None,
                ),
                STALL_FIELD => (format!("{} s", app.network.stall_secs), None),
                _ => (String::new(), None),
            };
            let bar = ratio.map(slider).unwrap_or_default();
            ListItem::new(format!("{name:<14} {value:<20} {bar}"))
        })
        .collect();
    let title = if cfg.enabled {
        " Network (applied live) "
    } else {
        " Network (impairment off) "
    };
    let mut state = ListState::default().with_selected(Some(app.network.field));
    f.render_stateful_widget(
        List::new(items)
            .block(Block::bordered().title(title))
            .highlight_style(Style::new().add_modifier(Modifier::REVERSED)),
        left,
        &mut state,
    );

    let mut lines = vec![Line::from("Presets (p applies the next):").bold()];
    for (i, preset) in PRESETS.iter().enumerate() {
        let marker = if i == app.network.next_preset {
            "›"
        } else {
            " "
        };
        lines.push(Line::from(format!(
            "{marker} {:<12} ↑{} ↓{}",
            preset.name,
            summary(&preset.up),
            summary(&preset.down)
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(match app.net.stall_remaining() {
        Some(d) => format!("Stalled for {:.1} s more", d.as_secs_f64()),
        None => "Not stalled".into(),
    }));
    lines.push(Line::from(""));
    let tunnels = app.net.tunnels();
    lines.push(Line::from(format!("Proxy connections: {}", tunnels.len())).bold());
    for t in tunnels.iter().take(30) {
        lines.push(Line::from(format!(
            "{}  ↑{} ↓{}",
            t.target,
            human_bytes(t.up_bytes),
            human_bytes(t.down_bytes)
        )));
    }
    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(" Status ")),
        right,
    );
}

fn human_bytes(n: u64) -> String {
    match n {
        0..1_024 => format!("{n} B"),
        1_024..1_048_576 => format!("{:.1} KiB", n as f64 / 1024.0),
        _ => format!("{:.1} MiB", n as f64 / 1_048_576.0),
    }
}

fn draw_rules(f: &mut Frame, area: Rect, app: &App) {
    let rows: Vec<Row> = app
        .rules
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let pattern = match &r.pattern {
                None => "any".to_string(),
                Some(wsi_core::Pattern::Substring(s)) => format!("contains {s:?}"),
                Some(wsi_core::Pattern::Regex(s)) => format!("/{s}/"),
            };
            let row = Row::new(vec![
                Cell::from(if r.enabled { "on" } else { "off" }),
                Cell::from(format!("#{}", r.id)),
                Cell::from(r.direction.map_or("both", |d| d.label())),
                Cell::from(if r.url_contains.is_empty() {
                    "*".to_string()
                } else {
                    r.url_contains.clone()
                }),
                Cell::from(pattern),
                Cell::from(format!("{:.0}%", r.probability * 100.0)),
                Cell::from(r.action.label()),
            ]);
            let style = if r.enabled {
                Style::new()
            } else {
                Style::new().fg(Color::DarkGray)
            };
            let style = if i == app.rules_view.selected {
                style.add_modifier(Modifier::REVERSED)
            } else {
                style
            };
            row.style(style)
        })
        .collect();
    let table = Table::new(
        rows,
        [
            Constraint::Length(4),
            Constraint::Length(5),
            Constraint::Length(5),
            Constraint::Percentage(25),
            Constraint::Percentage(25),
            Constraint::Length(5),
            Constraint::Min(10),
        ],
    )
    .header(
        Row::new(["On", "Id", "Dir", "URL contains", "Match", "Prob", "Action"])
            .add_modifier(Modifier::BOLD),
    )
    .block(
        Block::bordered().title(" Message rules (first match whose dice roll succeeds applies) "),
    );
    f.render_widget(table, area);

    if let Some(form) = &app.rules_view.form {
        draw_form(f, area, form);
    }
}

fn draw_form(f: &mut Frame, area: Rect, form: &RuleForm) {
    let width = area.width.min(70);
    let height = (FORM_FIELDS.len() as u16 + 2).min(area.height);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let cursor = |field: usize| {
        if form.editing && form.field == field {
            "█"
        } else {
            ""
        }
    };
    let lines: Vec<Line> = FORM_FIELDS
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let value = match i {
                0 if form.url_contains.is_empty() && !form.editing => "(any URL)".to_string(),
                0 => format!("{}{}", form.url_contains, cursor(0)),
                1 => form.direction.map_or("both", |d| d.label()).to_string(),
                2 => match form.match_kind {
                    MatchKind::Any => "any content",
                    MatchKind::Substring => "substring",
                    MatchKind::Regex => "regex",
                }
                .to_string(),
                3 => format!("{}{}", form.pattern, cursor(3)),
                4 => format!("{:.0} %", form.probability * 100.0),
                5 => match form.action {
                    ActionKind::Drop => "drop",
                    ActionKind::Delay => "delay",
                    ActionKind::Duplicate => "duplicate",
                    ActionKind::Replace => "replace",
                }
                .to_string(),
                6 => format!("{} ms", form.delay_ms),
                7 => format!("{}{}", form.replace_with, cursor(7)),
                8 => (if form.enabled { "yes" } else { "no" }).to_string(),
                _ => String::new(),
            };
            let line = Line::from(format!("{name:<14} {value}"));
            if i == form.field {
                line.add_modifier(Modifier::REVERSED)
            } else {
                line
            }
        })
        .collect();
    let title = match form.id {
        Some(id) => format!(" Edit rule #{id} "),
        None => " New rule ".to_string(),
    };
    f.render_widget(Clear, popup);
    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(title)),
        popup,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use wsi_browser::LaunchOptions;
    use wsi_core::{Direction, Event};
    use wsi_netsim::NetControl;

    #[tokio::test]
    async fn every_tab_renders() {
        let (mut app, _channels) = App::new(
            NetControl::new(),
            "127.0.0.1:1".parse().unwrap(),
            LaunchOptions::new(std::env::temp_dir()),
            std::env::temp_dir(),
        );
        app.on_event(Event::Created {
            request_id: "1".into(),
            url: "ws://h/ws".into(),
        });
        app.on_event(Event::Frame {
            request_id: "1".into(),
            dir: Direction::Up,
            opcode: 1,
            payload: "hello\nworld".into(),
        });
        app.on_event(Event::Frame {
            request_id: "1".into(),
            dir: Direction::Down,
            opcode: 2,
            payload: "AAECAwQ=".into(),
        });
        app.on_event(Event::Fault {
            url: "ws://h/ws".into(),
            dir: Direction::Up,
            rule: 1,
            action: "drop".into(),
            size: 5,
            preview: "hello".into(),
        });
        app.rules.push(wsi_core::Rule::new(1));

        let mut terminal = Terminal::new(TestBackend::new(140, 40)).unwrap();
        for tab in Tab::ALL {
            app.tab = tab;
            terminal.draw(|f| draw(f, &mut app)).unwrap();
        }
        let screen = format!("{:?}", terminal.backend().buffer());
        assert!(screen.contains("Message rules"));

        app.tab = Tab::Traffic;
        app.traffic.follow = false;
        app.traffic.selected = 1;
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let screen = format!("{:?}", terminal.backend().buffer());
        assert!(screen.contains("000000  00 01 02 03 04"), "{screen}");

        app.tab = Tab::Rules;
        app.on_key(ratatui::crossterm::event::KeyEvent::from(
            ratatui::crossterm::event::KeyCode::Char('a'),
        ));
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let screen = format!("{:?}", terminal.backend().buffer());
        assert!(screen.contains("New rule"));

        let mut tiny = Terminal::new(TestBackend::new(20, 6)).unwrap();
        tiny.draw(|f| draw(f, &mut app)).unwrap();
    }
}
