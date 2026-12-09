//! Decode state shared by the UIs: schemas, settings and auto-decode rules. Captured payloads are never stored here.

use std::fs;
use std::path::{Path, PathBuf};

use prost_reflect::DynamicMessage;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};

use crate::json::message_to_json;
use crate::opcode::{PrefixMode, split_frame};
use crate::schema::{LoadReport, SchemaSet};
use crate::wire::{self, DEFAULT_LIMITS, Parsed, WireError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoRule {
    pub field_number: u32,
    pub field_value: u64,
    pub message_type: String,
}

const MAX_FIELD_NUMBER: u64 = 536_870_911;
const MAX_SAFE: u64 = (1 << 53) - 1;
const RULES_FORMAT: &str = "proto-inspector-rules";
const MAX_RULES_FILE: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    pub prefix: PrefixMode,
    /// Decode a frame with the first matching auto-decode rule.
    pub rules_enabled: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            prefix: PrefixMode::Detect,
            rules_enabled: true,
        }
    }
}

/// What is persisted between runs: schema locations, settings and rules, never traffic.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Config {
    pub schema_paths: Vec<PathBuf>,
    pub settings: Settings,
    pub rules: Vec<AutoRule>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypeSource {
    Rule,
    Opcode,
}

impl TypeSource {
    pub fn label(self) -> &'static str {
        match self {
            TypeSource::Rule => "auto-decode rule",
            TypeSource::Opcode => "opcode declared in the schema",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    /// Nothing to decode: an empty frame or an opcode with no body.
    Empty,
    /// Decoded with a schema.
    Decoded(Json),
    /// A type was chosen but the bytes do not fit it.
    SchemaError(String),
    /// No type chosen and the bytes are not valid protobuf.
    WireError(String),
    /// No type chosen; the wire view is still available.
    Raw,
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub status: Status,
    pub type_name: Option<String>,
    pub source: Option<TypeSource>,
    pub opcode: Option<u32>,
    pub body_len: usize,
}

impl Outcome {
    /// Short label for a message list row.
    pub fn row_label(&self) -> Option<String> {
        let op = self.opcode.map(|o| format!("#{o} "));
        let short = |t: &str| t.rsplit('.').next().unwrap_or(t).to_string();
        let text = match (&self.status, &self.type_name) {
            (Status::Decoded(_), Some(t)) => short(t),
            (Status::SchemaError(_), Some(t)) => format!("{}?", short(t)),
            (Status::Empty, _) if self.opcode.is_some() => "no body".into(),
            _ if self.opcode.is_some() => String::new(),
            _ => return None,
        };
        Some(
            format!("{}{text}", op.unwrap_or_default())
                .trim_end()
                .to_string(),
        )
    }
}

/// A user's message key: stable for the life of the log (see `Store` sequence numbers).
pub type FrameKey = u64;

#[derive(Default)]
pub struct ProtoSession {
    pub schemas: SchemaSet,
    pub settings: Settings,
    rules: Vec<AutoRule>,
    schema_paths: Vec<PathBuf>,
    /// Bumped on every change that can alter an outcome, so callers can cache by it.
    generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Sent,
    Received,
}

impl ProtoSession {
    pub fn from_config(config: Config) -> (ProtoSession, Vec<LoadReport>) {
        let mut session = ProtoSession {
            settings: config.settings,
            rules: validate_rules(config.rules.into_iter().map(|r| json!(r)).collect()),
            // Kept even when a path is missing right now, e.g. an unplugged drive.
            schema_paths: config.schema_paths,
            ..Default::default()
        };
        let reports = session.reload();
        (session, reports)
    }

    pub fn config(&self) -> Config {
        Config {
            schema_paths: self.schema_paths.clone(),
            settings: self.settings,
            rules: self.rules.clone(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn touch(&mut self) {
        self.generation += 1;
    }

    pub fn schema_paths(&self) -> &[PathBuf] {
        &self.schema_paths
    }

    pub fn load_path(&mut self, path: &Path) -> LoadReport {
        let report = self.schemas.load_path(path);
        if !self.schema_paths.iter().any(|p| p == path) && report.loaded > 0 {
            self.schema_paths.push(path.to_path_buf());
        }
        self.touch();
        report
    }

    /// Reads every remembered path again, so edits to the `.proto` files take effect.
    pub fn reload(&mut self) -> Vec<LoadReport> {
        self.schemas.clear();
        let paths = self.schema_paths.clone();
        let reports = paths.iter().map(|p| self.schemas.load_path(p)).collect();
        self.touch();
        reports
    }

    pub fn forget_schemas(&mut self) {
        self.schemas.clear();
        self.schema_paths.clear();
        self.touch();
    }

    pub fn rules(&self) -> &[AutoRule] {
        &self.rules
    }

    pub fn set_rules(&mut self, rules: Vec<AutoRule>) {
        self.rules = rules;
        self.touch();
    }

    /// The protobuf body of a frame after any opcode prefix.
    pub fn body<'a>(&self, frame: &'a [u8]) -> (Option<u32>, &'a [u8]) {
        split_frame(frame, self.settings.prefix, self.schemas.opcodes())
    }

    pub fn wire(&self, frame: &[u8]) -> Result<Parsed, WireError> {
        wire::parse(self.body(frame).1, &DEFAULT_LIMITS)
    }

    /// Precedence: a rule, then the schema's opcode declaration. Nothing is guessed.
    pub fn decode(&self, frame: &[u8], dir: Direction) -> Outcome {
        let (opcode, body) = self.body(frame);
        let mut out = Outcome {
            status: Status::Raw,
            type_name: None,
            source: None,
            opcode,
            body_len: body.len(),
        };
        if body.is_empty() {
            out.status = Status::Empty;
            return out;
        }
        let chosen = if self.settings.rules_enabled {
            self.rule_type(body)
        } else {
            None
        }
        .map(|t| (t, TypeSource::Rule))
        .or_else(|| {
            let entry = self.schemas.opcodes().get(&opcode?)?;
            let t = match dir {
                Direction::Sent => entry.request.clone(),
                Direction::Received => entry.response.clone(),
            };
            t.map(|t| (t, TypeSource::Opcode))
        });
        let Some((type_name, source)) = chosen else {
            out.status = match wire::parse(body, &DEFAULT_LIMITS) {
                Ok(_) => Status::Raw,
                Err(e) => Status::WireError(e.to_string()),
            };
            return out;
        };
        out.status = match self.decode_as(&type_name, body) {
            Ok(json) => Status::Decoded(json),
            Err(e) => Status::SchemaError(e),
        };
        out.type_name = Some(type_name);
        out.source = Some(source);
        out
    }

    pub fn decode_as(&self, type_name: &str, body: &[u8]) -> Result<Json, String> {
        let pool = self.schemas.pool().ok_or("no schema loaded")?;
        let desc = pool
            .get_message_by_name(type_name)
            .ok_or_else(|| format!("type {type_name} is not in the loaded schema"))?;
        let msg = DynamicMessage::decode(desc, body).map_err(|e| e.to_string())?;
        Ok(message_to_json(&msg))
    }

    fn rule_type(&self, body: &[u8]) -> Option<String> {
        if self.rules.is_empty() {
            return None;
        }
        let varints = wire::top_level_varints(body)?;
        self.rules
            .iter()
            .find(|r| varints.contains(&(r.field_number, r.field_value)))
            .map(|r| r.message_type.clone())
    }

    pub fn export_rules(&self, exported_at: &str) -> Json {
        json!({
            "format": RULES_FORMAT,
            "version": 1,
            "exportedAt": exported_at,
            "rules": self.rules,
        })
    }
}

/// Keeps every entry that is a valid rule and drops the rest, including duplicates of
/// an earlier field/value pair. The file is untrusted input.
pub fn validate_rules(raw: Vec<Json>) -> Vec<AutoRule> {
    let mut rules: Vec<AutoRule> = Vec::new();
    for item in raw {
        let field = item.get("fieldNumber").and_then(Json::as_u64);
        let value = item.get("fieldValue").and_then(Json::as_u64);
        let ty = item
            .get("messageType")
            .and_then(Json::as_str)
            .map(str::trim);
        let (Some(field), Some(value), Some(ty)) = (field, value, ty) else {
            continue;
        };
        if !(1..=MAX_FIELD_NUMBER).contains(&field) || value > MAX_SAFE || ty.is_empty() {
            continue;
        }
        if rules
            .iter()
            .any(|r| u64::from(r.field_number) == field && r.field_value == value)
        {
            continue;
        }
        rules.push(AutoRule {
            field_number: field as u32,
            field_value: value,
            message_type: ty.to_string(),
        });
    }
    rules
}

/// Reads a rules file written by this tool or by Proto Inspector: either
/// `{ "rules": [...] }` or a bare array. Returns the valid rules and how many were read.
pub fn import_rules(path: &Path) -> Result<(Vec<AutoRule>, usize), String> {
    let size = fs::metadata(path).map_err(|e| e.to_string())?.len();
    if size > MAX_RULES_FILE {
        return Err("file is larger than 1 MiB".into());
    }
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let parsed: Json = serde_json::from_str(&text).map_err(|_| "not a JSON file".to_string())?;
    let raw = match parsed {
        Json::Array(items) => items,
        Json::Object(mut obj) => match obj.remove("rules") {
            Some(Json::Array(items)) => items,
            _ => return Err("no rules array found in the file".into()),
        },
        _ => return Err("no rules array found in the file".into()),
    };
    let total = raw.len();
    Ok((validate_rules(raw), total))
}

pub fn load_config(path: &Path) -> Config {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn save_config(path: &Path, config: &Config) -> std::io::Result<()> {
    write_json(path, config)
}

pub(crate) fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(value).map_err(std::io::Error::other)?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    // Write then rename, so a crash mid-write leaves the previous file intact.
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

/// `%LOCALAPPDATA%\ws-inspector\proto.json`, next to the browser profile.
pub fn default_config_path() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("ws-inspector")
        .join("proto.json")
}
