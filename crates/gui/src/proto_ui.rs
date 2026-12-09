//! Protobuf decoding in the window: the Protobuf tab and the decoded view of a frame.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use eframe::egui::{self, RichText, TextEdit, Ui};
use egui_extras::{Column, TableBuilder};
use wsi_core::{Connection, Direction, EntryKind, LogEntry, OPCODE_BINARY, now_ms};
use wsi_proto::registry::{load_registry_config, save_registry_config};
use wsi_proto::session::{self, FrameKey, import_rules};
use wsi_proto::{
    Binding, Choice, ConnInfo, Decoded, DecoderRegistry, Match, PrefixMode, Profile, ProfileId,
    ProtoSession, Resolution, Status,
};

use crate::{ERROR_COLOR, FAULT_COLOR, Gui, ROW_HEIGHT, one_line, section};

const ROW_CACHE_LIMIT: usize = 100_000;
const RULES_AI_PROMPT: &str = r#"Read the game code and the .proto files, then write a JSON file of auto-decode rules for a WebSocket protobuf inspector.

A rule says: when a message's TOP-LEVEL varint field `fieldNumber` equals `fieldValue`, decode the message as `messageType`. Typical source: a message-id / opcode / cmd / type field with an enum value per message.

Output ONLY this JSON, no prose:
{
  "format": "proto-inspector-rules",
  "version": 1,
  "rules": [
    { "fieldNumber": 1, "fieldValue": 1002, "messageType": "game.LoginRequest" }
  ]
}

Constraints:
- fieldNumber: integer 1..536870911, the field number of the varint (int32/uint32/int64/enum/bool) in the .proto.
- fieldValue: integer >= 0 and <= 9007199254740991.
- messageType: fully qualified name (package.Message), exactly as in the loaded .proto files.
- Every (fieldNumber, fieldValue) pair must be unique; the first rule wins, so list more specific ones first.
- Only the top-level field is inspected; skip messages that can only be told apart by nested or length-delimited fields.
- Skip any message you cannot map with certainty. Do not guess.
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailView {
    Decoded,
    Wire,
    Hex,
}

pub(crate) struct ProtoUi {
    pub registry: DecoderRegistry,
    /// The profile the Protobuf tab edits. Always one that exists.
    selected: ProfileId,
    config_path: Option<PathBuf>,
    pub view: DetailView,
    notes: Vec<String>,
    new_rule: [String; 3],
    new_binding: (BindKind, String),
    /// Row text per frame, valid for `rows_generation`.
    rows: HashMap<FrameKey, Option<String>>,
    rows_generation: u64,
}

impl Default for ProtoUi {
    fn default() -> Self {
        let mut registry = DecoderRegistry::default();
        let selected = registry.add_profile("Default");
        ProtoUi {
            registry,
            selected,
            config_path: None,
            view: DetailView::Decoded,
            notes: Vec::new(),
            new_rule: Default::default(),
            new_binding: (BindKind::Url, String::new()),
            rows: HashMap::new(),
            rows_generation: 0,
        }
    }
}

/// The bytes of a binary frame and which way it went.
pub(crate) fn binary_frame(e: &LogEntry) -> Option<(Vec<u8>, Direction)> {
    match &e.kind {
        EntryKind::Frame {
            dir,
            opcode,
            payload,
            ..
        } if *opcode == OPCODE_BINARY => BASE64.decode(payload).ok().map(|b| (b, *dir)),
        _ => None,
    }
}

fn side(dir: Direction) -> session::Direction {
    match dir {
        Direction::Up => session::Direction::Sent,
        Direction::Down => session::Direction::Received,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindKind {
    Url,
    Subprotocol,
}

impl BindKind {
    fn label(self) -> &'static str {
        match self {
            BindKind::Url => "URL contains",
            BindKind::Subprotocol => "Subprotocol",
        }
    }
}

fn direction_label(dir: Option<session::Direction>) -> &'static str {
    match dir {
        None => "both",
        Some(session::Direction::Sent) => "sent",
        Some(session::Direction::Received) => "received",
    }
}

/// A socket as the registry needs to see it, owned so it can outlive a borrow of the log.
pub(crate) struct ConnKey {
    id: usize,
    url: String,
    subprotocol: Option<String>,
}

impl ConnKey {
    pub fn new(id: Option<usize>, conn: Option<&Connection>) -> ConnKey {
        let subprotocol = conn.and_then(|c| {
            c.response_headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("sec-websocket-protocol"))
                .map(|(_, v)| v.clone())
        });
        ConnKey {
            id: id.unwrap_or(usize::MAX),
            url: conn.map(|c| c.url.clone()).unwrap_or_default(),
            subprotocol,
        }
    }

    fn info(&self) -> ConnInfo<'_> {
        ConnInfo {
            id: self.id,
            url: &self.url,
            subprotocol: self.subprotocol.as_deref(),
        }
    }
}

impl ProtoUi {
    /// A binding for this exact URL goes first; an earlier one for the same URL is replaced.
    fn bind_url(&mut self, url: &str, profile: ProfileId) {
        let matcher = Match::UrlContains(url.to_string());
        let mut bindings = vec![Binding {
            matcher: matcher.clone(),
            direction: None,
            profile,
        }];
        bindings.extend(
            self.registry
                .bindings()
                .iter()
                .filter(|b| !(b.matcher == matcher && b.direction.is_none()))
                .cloned(),
        );
        self.registry.set_bindings(bindings);
        self.save();
    }

    /// Short note for a socket in the list: which profile decodes it, if one is settled.
    pub fn socket_decoder(&self, conn: &Connection) -> Option<String> {
        let name = |id: ProfileId| self.registry.profile(id).map(|p| p.name.as_str());
        match self.registry.choice(conn.id) {
            Some(Choice::Off) => return Some("decoding off".into()),
            Some(Choice::Profile(id)) => return name(id).map(|n| format!("decode: {n}")),
            None => {}
        }
        let key = ConnKey::new(Some(conn.id), Some(conn));
        let info = key.info();
        let bound = self
            .registry
            .bound(&info, session::Direction::Sent)
            .or_else(|| self.registry.bound(&info, session::Direction::Received));
        if let Some(n) = bound.and_then(name) {
            return Some(format!("decode: {n}"));
        }
        self.registry
            .remembered(conn.id)
            .and_then(name)
            .map(|n| format!("decode: {n} (auto)"))
    }

    /// The session of the profile the Protobuf tab is editing.
    pub fn edited(&self) -> &ProtoSession {
        &self
            .registry
            .profile(self.selected)
            .expect("selected profile exists")
            .session
    }

    fn edited_profile(&self) -> &Profile {
        self.registry
            .profile(self.selected)
            .expect("selected profile exists")
    }

    /// A copy with the same schemas, prefix and rules, selected afterwards.
    fn duplicate_selected(&mut self) {
        let source = self.edited_profile();
        let name = format!("{} copy", source.name);
        let (paths, settings, rules) = (
            source.session.schema_paths().to_vec(),
            source.session.settings,
            source.session.rules().to_vec(),
        );
        let id = self.registry.add_profile(&name);
        if let Some(profile) = self.registry.profile_mut(id) {
            profile.session.settings = settings;
            profile.session.set_rules(rules);
            for path in &paths {
                let report = profile.session.load_path(path);
                self.notes.extend(report.problems);
            }
        }
        self.selected = id;
    }

    /// Counts as a change to the registry, so call it only to change something.
    pub fn edited_mut(&mut self) -> &mut ProtoSession {
        &mut self
            .registry
            .profile_mut(self.selected)
            .expect("selected profile exists")
            .session
    }

    /// Restores profiles, bindings and settings from `path`, and saves changes back to it.
    pub fn load_config(&mut self, path: PathBuf) {
        let (mut registry, reports) =
            DecoderRegistry::from_config(load_registry_config(&path));
        self.notes = reports
            .iter()
            .flat_map(|(_, r)| r.problems.iter().cloned())
            .collect();
        self.selected = match registry.profiles().first() {
            Some(p) => p.id,
            None => registry.add_profile("Default"),
        };
        self.registry = registry;
        self.config_path = Some(path);
    }

    fn save(&mut self) {
        if let Some(path) = &self.config_path
            && let Err(e) = save_registry_config(path, &self.registry.config())
        {
            self.notes.push(format!(
                "Could not save settings to {}: {e}",
                path.display()
            ));
        }
    }

    /// Text for a frame's Content cell, or `None` to show it as before.
    pub fn row_text(
        &mut self,
        key: FrameKey,
        entry: &LogEntry,
        conn: Option<&Connection>,
    ) -> Option<String> {
        let generation = self.registry.generation();
        if self.rows_generation != generation || self.rows.len() > ROW_CACHE_LIMIT {
            self.rows.clear();
            self.rows_generation = generation;
        }
        if let Some(text) = self.rows.get(&key) {
            return text.clone();
        }
        let text = binary_frame(entry).and_then(|(bytes, dir)| {
            let conn = ConnKey::new(entry.conn, conn);
            let out = self
                .registry
                .decode_frame(&conn.info(), &bytes, side(dir))
                .outcome?;
            let label = out.row_label()?;
            Some(match &out.status {
                Status::Decoded(json) => format!("[{label}] {}", one_line(&json.to_string(), 400)),
                _ => format!("[{label}]"),
            })
        });
        self.rows.insert(key, text.clone());
        text
    }

}

impl Gui {
    /// Controls and text for a binary frame in the detail pane.
    pub(crate) fn proto_detail(
        &mut self,
        ui: &mut Ui,
        bytes: &[u8],
        dir: Direction,
        conn: &ConnKey,
    ) -> String {
        let Decoded {
            resolution,
            outcome,
        } = self
            .proto
            .registry
            .decode_frame(&conn.info(), bytes, side(dir));
        let manual = self.proto.registry.choice(conn.id);
        let p = &self.proto;
        let name = |id: &ProfileId| {
            p.registry
                .profile(*id)
                .map_or("?", |profile| profile.name.as_str())
        };
        let names = |ids: &[ProfileId]| ids.iter().map(name).collect::<Vec<_>>().join(", ");
        let chosen = match &resolution {
            Resolution::Bound(id) | Resolution::Auto(id) => Some(*id),
            Resolution::Ambiguous(_) | Resolution::Unbound => None,
        };
        let profile_note = match &resolution {
            Resolution::Bound(id) if manual.is_some() => {
                format!("profile {} (chosen)", name(id))
            }
            Resolution::Bound(id) => format!("profile {} (bound)", name(id)),
            Resolution::Auto(id) => format!("profile {} (auto)", name(id)),
            Resolution::Ambiguous(ids) => format!("ambiguous: {}", names(ids)),
            Resolution::Unbound if manual == Some(Choice::Off) => "decoding off".to_string(),
            Resolution::Unbound => "no profile matches".to_string(),
        };
        let profiles: Vec<(ProfileId, String)> = p
            .registry
            .profiles()
            .iter()
            .map(|profile| (profile.id, profile.name.clone()))
            .collect();
        let current = match manual {
            None => "Auto".to_string(),
            Some(Choice::Off) => "Nothing".to_string(),
            Some(Choice::Profile(id)) => name(&id).to_string(),
        };
        let mut pick: Option<Option<Choice>> = None;
        let mut bind_to = None;
        let mut view = p.view;
        ui.horizontal(|ui| {
            ui.selectable_value(&mut view, DetailView::Decoded, "Decoded");
            ui.selectable_value(&mut view, DetailView::Wire, "Wire");
            ui.selectable_value(&mut view, DetailView::Hex, "Hex");
            ui.separator();
            let mut info = vec![profile_note];
            if let Some(out) = &outcome {
                if let Some(op) = out.opcode {
                    info.push(format!("opcode {op}"));
                }
                if let (Some(t), Some(s)) = (&out.type_name, out.source) {
                    info.push(format!("{t} ({})", s.label()));
                }
                info.push(format!("{} body bytes", out.body_len));
            } else {
                info.push(format!("{} bytes", bytes.len()));
            }
            ui.weak(info.join(" · "));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled_ui(!conn.url.is_empty(), |ui| {
                    ui.menu_button("Bind this URL to", |ui| {
                        for (id, profile_name) in &profiles {
                            if ui.button(profile_name).clicked() {
                                bind_to = Some(*id);
                                ui.close();
                            }
                        }
                    });
                });
                egui::ComboBox::from_label("Decode with")
                    .selected_text(&current)
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(manual.is_none(), "Auto").clicked() {
                            pick = Some(None);
                        }
                        for (id, profile_name) in &profiles {
                            let on = manual == Some(Choice::Profile(*id));
                            if ui.selectable_label(on, profile_name).clicked() {
                                pick = Some(Some(Choice::Profile(*id)));
                            }
                        }
                        if ui
                            .selectable_label(manual == Some(Choice::Off), "Nothing")
                            .clicked()
                        {
                            pick = Some(Some(Choice::Off));
                        }
                    });
            });
        });
        let bound_name = bind_to.map(|id| name(&id).to_string());
        let session = chosen
            .and_then(|id| p.registry.profile(id))
            .map_or_else(|| p.edited(), |profile| &profile.session);
        let text = match view {
            DetailView::Hex => crate::hex_detail(bytes),
            DetailView::Wire => match session.wire(bytes) {
                Ok(parsed) if parsed.fields.is_empty() => "(no fields)".into(),
                Ok(parsed) => format!(
                    "Field numbers and wire types only: names and types need a schema.\n\n{}",
                    wsi_proto::wire::render(&parsed)
                ),
                Err(e) => format!("Not valid protobuf: {e}"),
            },
            DetailView::Decoded => match outcome {
                Some(out) => match out.status {
                    Status::Decoded(json) => serde_json::to_string_pretty(&json).unwrap_or_default(),
                    Status::SchemaError(e) => format!(
                        "Does not decode as {}: {e}\n\nSee the Wire view for what the bytes contain.",
                        out.type_name.unwrap_or_default()
                    ),
                    Status::WireError(e) => format!("Not valid protobuf: {e}"),
                    Status::Empty if out.opcode.is_some() => "The frame is an opcode with no body.".into(),
                    Status::Empty => "Empty frame.".into(),
                    Status::Raw => "No auto-decode rule matches this frame. Add a rule in the Protobuf tab; \n                         the Wire view shows the fields without a schema."
                        .into(),
                },
                None => match &resolution {
                    Resolution::Ambiguous(ids) => format!(
                        "More than one profile decodes this frame: {}.\n\nBind this socket to one of them.",
                        names(ids)
                    ),
                    _ if bytes.is_empty() => "Empty frame.".into(),
                    _ => match session.wire(bytes) {
                        Ok(_) => "No profile decodes this frame: no rule or declared opcode matches.\n\nThe Wire view shows the fields without a schema."
                            .into(),
                        Err(e) => format!("Not valid protobuf: {e}"),
                    },
                },
            },
        };
        self.proto.view = view;
        if let Some(choice) = pick {
            self.proto.registry.set_choice(conn.id, choice);
        }
        if let (Some(id), Some(profile)) = (bind_to, bound_name) {
            self.proto.bind_url(&conn.url, id);
            self.status = format!("Bound {} to {profile}.", conn.url);
        }
        text
    }

    pub(crate) fn protobuf_tab(&mut self, ui: &mut Ui) {
        egui::ScrollArea::vertical()
            .auto_shrink(false)
            .show(ui, |ui| {
                self.profiles_section(ui);
                ui.add_space(8.0);
                self.bindings_section(ui);
                ui.add_space(8.0);
                self.schemas_section(ui);
                ui.add_space(8.0);
                self.decode_settings_section(ui);
                ui.add_space(8.0);
                self.auto_rules_section(ui);
            });
    }

    fn profiles_section(&mut self, ui: &mut Ui) {
        let p = &mut self.proto;
        let mut changed = false;
        let mut note = None;
        section(
            ui,
            "Profiles",
            "A profile has its own schemas, prefix and auto-decode rules, so sockets can use the same \
             opcode or message name for different types. The sections below edit the selected profile.",
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    for profile in p.registry.profiles() {
                        ui.selectable_value(&mut p.selected, profile.id, &profile.name);
                    }
                });
                let current = p.edited_profile();
                let mut name = current.name.clone();
                let mut in_auto = current.in_auto;
                let (was_name, was_auto) = (current.name.clone(), current.in_auto);
                ui.horizontal(|ui| {
                    let l = ui.label("Profile name");
                    ui.add(TextEdit::singleline(&mut name).desired_width(200.0))
                        .labelled_by(l.id);
                    ui.checkbox(&mut in_auto, "Use in auto-detect").on_hover_text(
                        "Sockets with no binding are matched to the only profile whose rule or opcode decodes the frame",
                    );
                });
                if name != was_name || in_auto != was_auto {
                    let selected = p.selected;
                    if let Some(profile) = p.registry.profile_mut(selected) {
                        profile.name = name;
                        profile.in_auto = in_auto;
                    }
                    changed = true;
                }
                ui.horizontal(|ui| {
                    if ui.button("Add profile").clicked() {
                        p.selected = p.registry.add_profile("New profile");
                        changed = true;
                    }
                    if ui.button("Duplicate profile").clicked() {
                        p.duplicate_selected();
                        changed = true;
                    }
                    let only = p.registry.profiles().len() <= 1;
                    if ui
                        .add_enabled(!only, egui::Button::new("Delete profile"))
                        .on_hover_text("Also removes the bindings that point at it")
                        .clicked()
                    {
                        let gone = p.selected;
                        p.registry.remove_profile(gone);
                        if let Some(first) = p.registry.profiles().first() {
                            p.selected = first.id;
                        }
                        note = Some("Profile deleted.".to_string());
                        changed = true;
                    }
                });
            },
        );
        if changed {
            p.save();
        }
        if let Some(n) = note {
            self.status = n;
        }
    }

    fn bindings_section(&mut self, ui: &mut Ui) {
        let p = &mut self.proto;
        let mut bindings = p.registry.bindings().to_vec();
        let mut changed = false;
        let mut note = None;
        section(
            ui,
            "Bindings",
            "A socket uses the profile of the first binding that matches it, top to bottom. A socket \
             with no match is auto-detected. You can also choose a profile for one socket in the \
             message detail.",
            |ui| {
                let mut remove = None;
                let mut swap = None;
                TableBuilder::new(ui)
                    .id_salt("bindings")
                    .striped(true)
                    .column(Column::exact(110.0))
                    .column(Column::initial(260.0).clip(true))
                    .column(Column::exact(80.0))
                    .column(Column::initial(160.0).clip(true))
                    .column(Column::exact(200.0))
                    .header(ROW_HEIGHT, |mut header| {
                        for title in ["Match", "Pattern", "Direction", "Profile", ""] {
                            header.col(|ui| {
                                ui.strong(title);
                            });
                        }
                    })
                    .body(|mut body| {
                        for (i, b) in bindings.iter().enumerate() {
                            body.row(ROW_HEIGHT + 4.0, |mut row| {
                                let (kind, pattern) = match &b.matcher {
                                    Match::UrlContains(s) => (BindKind::Url, s),
                                    Match::Subprotocol(s) => (BindKind::Subprotocol, s),
                                };
                                row.col(|ui| {
                                    ui.label(kind.label());
                                });
                                row.col(|ui| {
                                    ui.label(RichText::new(pattern).monospace());
                                });
                                row.col(|ui| {
                                    ui.label(direction_label(b.direction));
                                });
                                row.col(|ui| {
                                    let name = p
                                        .registry
                                        .profile(b.profile)
                                        .map_or("?", |profile| profile.name.as_str());
                                    ui.label(name);
                                });
                                row.col(|ui| {
                                    if ui
                                        .add_enabled(i > 0, egui::Button::new("Up").small())
                                        .clicked()
                                    {
                                        swap = Some((i - 1, i));
                                    }
                                    if ui
                                        .add_enabled(
                                            i + 1 < bindings.len(),
                                            egui::Button::new("Down").small(),
                                        )
                                        .clicked()
                                    {
                                        swap = Some((i, i + 1));
                                    }
                                    if ui.small_button("Remove binding").clicked() {
                                        remove = Some(i);
                                    }
                                });
                            });
                        }
                    });
                if let Some((a, b)) = swap {
                    bindings.swap(a, b);
                    changed = true;
                } else if let Some(i) = remove {
                    bindings.remove(i);
                    changed = true;
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let (kind, pattern) = &mut p.new_binding;
                    egui::ComboBox::from_label("Match kind")
                        .selected_text(kind.label())
                        .show_ui(ui, |ui| {
                            for k in [BindKind::Url, BindKind::Subprotocol] {
                                ui.selectable_value(kind, k, k.label());
                            }
                        });
                    let l = ui.label("Bind pattern");
                    ui.add(
                        TextEdit::singleline(pattern)
                            .hint_text("e.g. /lobby")
                            .desired_width(240.0),
                    )
                    .labelled_by(l.id);
                    if ui.button("Add binding").clicked() {
                        let text = pattern.trim().to_string();
                        if text.is_empty() {
                            note = Some("Binding not added: the pattern is empty.".to_string());
                        } else {
                            let matcher = match kind {
                                BindKind::Url => Match::UrlContains(text),
                                BindKind::Subprotocol => Match::Subprotocol(text),
                            };
                            bindings.push(Binding {
                                matcher,
                                direction: None,
                                profile: p.selected,
                            });
                            pattern.clear();
                            changed = true;
                            note = Some("Binding added for the selected profile.".to_string());
                        }
                    }
                });
                ui.weak("A new binding points at the profile selected above and applies to both directions.");
            },
        );
        if changed {
            p.registry.set_bindings(bindings);
            p.save();
        }
        if let Some(n) = note {
            self.status = n;
        }
    }

    fn schemas_section(&mut self, ui: &mut Ui) {
        let p = &mut self.proto;
        let mut status = None;
        section(
            ui,
            "Schemas",
            "A file keeps its bare name for imports; a folder keeps each file's path relative to it, \
             so `import \"realtime/realtime.proto\"` resolves as in a build. google/protobuf/* is built in.",
            |ui| {
                ui.horizontal(|ui| {
                    let mut picked: Vec<PathBuf> = Vec::new();
                    if ui.button("Choose files…").clicked() {
                        picked = rfd::FileDialog::new()
                            .add_filter("Protobuf", &["proto"])
                            .pick_files()
                            .unwrap_or_default();
                    }
                    if ui.button("Choose folder…").clicked() {
                        picked.extend(rfd::FileDialog::new().pick_folder());
                    }
                    if !picked.is_empty() {
                        p.notes.clear();
                        let mut loaded = 0;
                        for path in &picked {
                            let report = p.edited_mut().load_path(path);
                            loaded += report.loaded;
                            p.notes.extend(report.problems);
                        }
                        status = Some(format!(
                            "{} path(s) chosen, {loaded} file(s) loaded.",
                            picked.len()
                        ));
                    }
                    if ui
                        .add_enabled(
                            !p.edited().schema_paths().is_empty(),
                            egui::Button::new("Reload"),
                        )
                        .on_hover_text(
                            "Read every loaded path again after editing the .proto files",
                        )
                        .clicked()
                    {
                        let reports = p.edited_mut().reload();
                        p.notes = reports.iter().flat_map(|r| r.problems.clone()).collect();
                        status = Some("Schemas reloaded.".into());
                    }
                    if ui
                        .add_enabled(
                            !p.edited().schemas.is_empty(),
                            egui::Button::new("Remove all"),
                        )
                        .clicked()
                    {
                        p.edited_mut().forget_schemas();
                        p.notes.clear();
                        status = Some("Schemas removed.".into());
                    }
                });
                ui.add_space(6.0);
                let schemas = &p.edited().schemas;
                ui.label(format!(
                    "{} file(s), {} message type(s), {} opcode(s) declared",
                    schemas.file_names().count(),
                    schemas.types().len(),
                    schemas.opcodes().len()
                ));
                for path in p.edited().schema_paths() {
                    ui.weak(format!("from {}", path.display()));
                }
                let problems: Vec<&String> = p.notes.iter().chain(schemas.problems()).collect();
                if !problems.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("{} problem(s)", problems.len())).color(ERROR_COLOR),
                    );
                    egui::ScrollArea::vertical()
                        .id_salt("schema_problems")
                        .max_height(140.0)
                        .show(ui, |ui| {
                            for problem in problems {
                                ui.label(RichText::new(problem).small().monospace());
                            }
                        });
                }
                egui::CollapsingHeader::new("Loaded files")
                    .id_salt("schema_files")
                    .show(ui, |ui| {
                        for name in schemas.file_names() {
                            ui.label(RichText::new(name).monospace());
                        }
                    });
            },
        );
        if let Some(s) = status {
            self.status = s;
            self.proto.save();
        }
    }

    fn decode_settings_section(&mut self, ui: &mut Ui) {
        let p = &mut self.proto;
        let before = p.edited().settings;
        let mut settings = before;
        section(
            ui,
            "Decoding",
            "An enabled rule wins; then the opcode the schema declares.",
            |ui| {
                ui.label("Frame prefix");
                for mode in PrefixMode::ALL {
                    ui.radio_value(&mut settings.prefix, mode, mode.label());
                }
                ui.weak(
                    "Detect strips a big-endian 4-byte opcode only when an enum value's comment \
                     declares it (`// opcode: 1002`, `// request: X`, `// response: Y`) and the rest of the frame parses.",
                );
            },
        );
        if settings != before {
            let session = p.edited_mut();
            session.settings = settings;
            session.touch();
            p.save();
        }
    }

    fn auto_rules_section(&mut self, ui: &mut Ui) {
        let p = &mut self.proto;
        let mut enabled = p.edited().settings.rules_enabled;
        let mut rules = p.edited().rules().to_vec();
        let mut changed = false;
        let mut note = None;
        section(
            ui,
            "Auto-decode rules",
            "When a message's top-level varint field equals the value, decode it as the type. \
             Rules are tried top to bottom; nested and length-delimited fields are not inspected.",
            |ui| {
                ui.checkbox(&mut enabled, "Enable auto-decode rules");
                ui.add_enabled_ui(enabled, |ui| {
                let mut remove = None;
                TableBuilder::new(ui)
                    .id_salt("auto_rules")
                    .striped(true)
                    .column(Column::exact(80.0))
                    .column(Column::exact(140.0))
                    .column(Column::initial(320.0).clip(true))
                    .column(Column::exact(80.0))
                    .header(ROW_HEIGHT, |mut header| {
                        for title in ["Field", "Value", "Decode as", ""] {
                            header.col(|ui| {
                                ui.strong(title);
                            });
                        }
                    })
                    .body(|mut body| {
                        for (i, rule) in rules.iter().enumerate() {
                            body.row(ROW_HEIGHT + 4.0, |mut row| {
                                row.col(|ui| {
                                    ui.label(rule.field_number.to_string());
                                });
                                row.col(|ui| {
                                    ui.label(rule.field_value.to_string());
                                });
                                row.col(|ui| {
                                    let known =
                                        p.edited().schemas.types().contains(&rule.message_type);
                                    let text = RichText::new(&rule.message_type).monospace();
                                    ui.label(if known || p.edited().schemas.is_empty() {
                                        text
                                    } else {
                                        text.color(FAULT_COLOR)
                                    });
                                });
                                row.col(|ui| {
                                    if ui.small_button("Remove").clicked() {
                                        remove = Some(i);
                                    }
                                });
                            });
                        }
                    });
                if let Some(i) = remove {
                    rules.remove(i);
                    changed = true;
                }
                ui.add_space(6.0);
                if ui
                    .add_enabled(!rules.is_empty(), egui::Button::new("Remove all rules"))
                    .clicked()
                {
                    rules.clear();
                    changed = true;
                }
                ui.horizontal(|ui| {
                    let [field, value, ty] = &mut p.new_rule;
                    let l = ui.label("Field");
                    ui.add(TextEdit::singleline(field).desired_width(60.0)).labelled_by(l.id);
                    let l = ui.label("Value");
                    ui.add(TextEdit::singleline(value).desired_width(100.0)).labelled_by(l.id);
                    let l = ui.label("Type");
                    ui.add(
                        TextEdit::singleline(ty)
                            .hint_text("package.Message")
                            .desired_width(260.0),
                    )
                    .labelled_by(l.id);
                    if ui.button("Add rule").clicked() {
                        let candidate = serde_json::json!({
                            "fieldNumber": field.trim().parse::<u64>().ok(),
                            "fieldValue": value.trim().parse::<u64>().ok(),
                            "messageType": ty.trim(),
                        });
                        let mut next: Vec<serde_json::Value> =
                            rules.iter().map(|r| serde_json::json!(r)).collect();
                        next.push(candidate);
                        let validated = session::validate_rules(next);
                        if validated.len() > rules.len() {
                            rules = validated;
                            changed = true;
                            p.new_rule = Default::default();
                        } else {
                            note = Some(
                                "Rule not added: field must be 1–536870911, value a non-negative integer, \
                                 the type non-empty, and the field/value pair new."
                                    .to_string(),
                            );
                        }
                    }
                });
                ui.horizontal(|ui| {
                    if ui.button("Import rules…").clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("JSON", &["json"])
                            .pick_file()
                    {
                        note = Some(match import_rules(&path) {
                            Ok((imported, total)) if imported.is_empty() => {
                                format!("No usable rules in the file ({total} entries rejected).")
                            }
                            Ok((imported, total)) => {
                                let n = imported.len();
                                rules = imported;
                                changed = true;
                                format!("{n} of {total} rule(s) imported; they replace the list.")
                            }
                            Err(e) => format!("Import failed: {e}"),
                        });
                    }
                    if ui
                        .button("Copy AI prompt")
                        .on_hover_text("Copy a prompt to give an AI together with your code, so it writes a rules file to import")
                        .clicked()
                    {
                        ui.ctx().copy_text(RULES_AI_PROMPT.to_string());
                        note = Some("AI prompt copied to the clipboard.".into());
                    }
                    if ui
                        .add_enabled(!rules.is_empty(), egui::Button::new("Export rules…"))
                        .clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("JSON", &["json"])
                            .set_file_name("auto-decode-rules.json")
                            .save_file()
                    {
                        let doc = p.edited().export_rules(&format!("{}", now_ms() as u64));
                        note = Some(
                            match std::fs::write(
                                &path,
                                serde_json::to_string_pretty(&doc).unwrap_or_default(),
                            ) {
                                Ok(()) => format!(
                                    "{} rule(s) exported to {}",
                                    rules.len(),
                                    path.display()
                                ),
                                Err(e) => format!("Export failed: {e}"),
                            },
                        );
                    }
                });
                ui.weak("The file format is shared with Proto Inspector.");
                });
            },
        );
        if enabled != p.edited().settings.rules_enabled {
            let session = p.edited_mut();
            session.settings.rules_enabled = enabled;
            session.touch();
            p.save();
        }
        if changed {
            p.edited_mut().set_rules(rules);
            p.save();
        }
        if let Some(n) = note {
            self.status = n;
        }
    }

    /// Restores schemas, settings and rules from a JSON file and keeps it up to date.
    pub fn load_proto_config(&mut self, path: PathBuf) {
        self.proto.load_config(path);
    }

    /// Loads a `.proto` file or folder and reports the result in the status bar.
    pub fn load_proto_path(&mut self, path: &Path) {
        let report = self.proto.edited_mut().load_path(path);
        self.status = format!("{}: {}", path.display(), report.summary());
        self.proto.notes = report.problems;
        self.proto.save();
    }

    /// Loads a `.proto` file or folder into the profile called `profile`, creating it if
    /// there is none.
    pub fn load_proto_path_into(&mut self, profile: &str, path: &Path) {
        let profile = profile.trim();
        let existing = self
            .proto
            .registry
            .profiles()
            .iter()
            .find(|p| p.name == profile)
            .map(|p| p.id);
        let id = existing.unwrap_or_else(|| self.proto.registry.add_profile(profile));
        let Some(target) = self.proto.registry.profile_mut(id) else {
            return;
        };
        let report = target.session.load_path(path);
        self.status = format!("{profile}: {}: {}", path.display(), report.summary());
        self.proto.notes = report.problems;
        self.proto.save();
    }

    pub fn decoders(&self) -> &DecoderRegistry {
        &self.proto.registry
    }

    pub fn decoders_mut(&mut self) -> &mut DecoderRegistry {
        &mut self.proto.registry
    }

    /// The session of the profile the Protobuf tab is editing.
    pub fn proto(&self) -> &ProtoSession {
        self.proto.edited()
    }

    pub fn proto_mut(&mut self) -> &mut ProtoSession {
        self.proto.edited_mut()
    }
}
